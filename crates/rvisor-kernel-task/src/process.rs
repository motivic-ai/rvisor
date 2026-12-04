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

use core::fmt;
use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SA_NOCLDSTOP, SA_NOCLDWAIT, SI_KERNEL, SIG_IGN, SIGCHLD, SIGCONT, SIGHUP, SIGKILL, SIGSTOP,
    SIGTRAP, SS_DISABLE, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FsContext, Task, ThreadGroup, WaitQueue};
use rvisor_kernel_table::{
    DeferredList, GlobalWriteGuard, Handle, ListHead, ListLinks, Plain, PrivateOwner,
    ReadLockToken, RegisteredThread, define_plain,
};

use crate::cputime::CpuTimes;
use crate::regs::{TaskFpState, TaskGeneralRegs};
use crate::signal::{PendingSignalQueue, is_valid_signal};
use crate::tables::{
    GROUP_STOP_COUNT_SHIFT, GROUP_STOP_DEQUEUED, GROUP_STOPPED, SpawnedTask, TASK_FLAG_EXITING,
    TASK_STOP_PENDING, TaskHandleSet, TaskTables,
};
use crate::wait::{WaitKind, WaitResult};
use crate::wait_queue::WakeKind;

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

/// Allowed option bits for [`TaskTables::wait_for_child`].
const WAIT4_VALID_OPTIONS: u32 =
    WNOHANG | WUNTRACED | WCONTINUED | WNOWAIT | WNOTHREAD | WALL | WCLONE | WSKIP_EXITED;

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

/// What [`TaskTables::enter_group_stop`] did.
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

/// Configuration for [`TaskTables::clone_thread_with_options`] (`CLONE_THREAD`).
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

/// Per-tracee ptrace attachment state stored in [`TaskTables::ptrace`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PtraceState {
    pub tracer: Handle<ThreadGroup>,
    pub options: u32,
    pub stop_event: u32,
}

/// Configuration for [`TaskTables::fork_process`] (`fork` / `clone` without `CLONE_THREAD`).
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

/// Summary returned by [`TaskTables::exit_task_with_status`].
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

/// Child status returned by [`TaskTables::wait_for_child`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WaitChildResult {
    pub pid: u32,
    pub wstatus: i32,
    /// CPU time of a reaped child and its reaped descendants (zero for other events).
    pub cpu: CpuTimes,
}

/// Error or early-interrupt outcome returned by [`TaskTables::wait_for_child`].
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

// ============================================================================
// TaskTables F7 & F10 Process Tree / Threading / wait4 Methods
// ============================================================================

impl TaskTables {
    /// Spawn a new thread (`CLONE_THREAD`) inside the calling task's
    /// [`ThreadGroup`], inheriting its shared `SignalHandlers`, `AddressSpace`,
    /// `FdTable`, `FsContext`, `Credentials`, `Namespace`, and `tgid`, while
    /// assigning a unique `tid` and independent per-task `blocked_mask`,
    /// `sigaltstack`, `tpidr_el0` (TLS), `clear_child_tid`, `set_child_tid`,
    /// and a fresh empty `robust_list`.
    pub fn clone_thread_with_options(
        &self,
        parent_owner: &PrivateOwner<Task>,
        options: ThreadCloneOptions,
        thread: &RegisteredThread,
    ) -> Result<SpawnedTask, HostError> {
        let parent_task = parent_owner.handle();
        let parent_meta = self
            .task_meta(thread, parent_task)
            .ok_or(HostError::NotFound)?;
        let tg = parent_meta.thread_group;

        let handles = match options.handles {
            Some(h) => h,
            None => self
                .task_handles(thread, parent_task)
                .ok_or(HostError::NotFound)?,
        };
        let blocked = options
            .blocked_mask
            .unwrap_or_else(|| self.blocked_mask(parent_owner));

        let mut child_regs = options
            .general_regs
            .unwrap_or_else(|| *self.general_regs(parent_owner));
        child_regs.x[0] = 0;
        child_regs.tpidr_el0 = options.tls;
        if let Some(sp) = options.stack_sp {
            child_regs.sp = sp;
        }
        let child_fp = options
            .fp_state
            .unwrap_or_else(|| *self.fp_state(parent_owner));
        let child_fp_ext = if options.fp_state.is_none() {
            self.fp_ext_state(parent_owner)
        } else {
            None
        };

        let mut spawned = self.clone_thread(tg, blocked, thread, handles)?;
        self.set_comm(spawned.task, &self.comm(parent_task));
        self.set_task_identity_flags(spawned.task, self.task_identity_flags(parent_task));
        let _ = self.set_cpu_affinity(spawned.task, self.cpu_affinity(parent_task));
        let _ = self.set_caps(spawned.task, self.caps(parent_task));
        self.set_task_credentials_by_handle(spawned.task, self.task_credentials(parent_owner));
        self.set_task_groups_by_handle(spawned.task, self.task_groups(parent_task));
        *self.general_regs_mut(&mut spawned.owner) = child_regs;
        *self.fp_state_mut(&mut spawned.owner) = child_fp;
        self.set_fp_ext_state(&mut spawned.owner, child_fp_ext);
        {
            let priv_st = self.private_state_mut(&mut spawned.owner);
            priv_st.clear_child_tid = options.clear_child_tid;
            priv_st.set_child_tid = options.set_child_tid;
            priv_st.robust_list_head = 0;
            priv_st.robust_list_len = 0;
            if let Some(ss) = options.sigaltstack {
                priv_st.sigaltstack_sp = ss.sp;
                priv_st.sigaltstack_size = ss.size;
                priv_st.sigaltstack_flags = ss.flags;
            } else {
                priv_st.sigaltstack_sp = 0;
                priv_st.sigaltstack_size = 0;
                priv_st.sigaltstack_flags = SS_DISABLE;
            }
        }

        Ok(spawned)
    }

    /// Spawn a new child process (`ThreadGroup` + leader `Task`) forked from
    /// `parent_owner`, with `pid == tid`, linked into parent's children list
    /// under `LockLevel::ProcessTree`, inheriting `ppid`, `pgid`, `sid`,
    /// cloned or shared `SignalHandlers`, cloned `blocked_mask`, registers
    /// (`x[0] = 0`), FP state, `sigaltstack`, and configured `exit_signal`
    /// (default `SIGCHLD`).
    pub fn fork_process(
        &self,
        parent_owner: &PrivateOwner<Task>,
        options: ForkOptions,
        thread: &RegisteredThread,
    ) -> Result<SpawnedTask, HostError> {
        let parent_task = parent_owner.handle();
        let parent_meta = self
            .task_meta(thread, parent_task)
            .ok_or(HostError::NotFound)?;
        let parent_tg = parent_meta.thread_group;

        let exit_sig = if options.exit_signal == 0 || is_valid_signal(options.exit_signal) {
            options.exit_signal
        } else {
            return Err(HostError::InvalidArgument);
        };

        let blocked = options
            .blocked_mask
            .unwrap_or_else(|| self.blocked_mask(parent_owner));
        let mut child_regs = *self.general_regs(parent_owner);
        child_regs.x[0] = 0;
        if let Some(tls) = options.tls {
            child_regs.tpidr_el0 = tls;
        }
        if let Some(sp) = options.child_sp {
            child_regs.sp = sp;
        }
        let child_fp = *self.fp_state(parent_owner);
        let child_fp_ext = self.fp_ext_state(parent_owner);
        let parent_altstack = self.private_state(parent_owner).signal_stack();

        if options.clone_parent {
            let pt_guard = self.process_tree_lock.read();
            let has_parent = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, parent_tg)
                .is_some_and(|l| l.parent.is_valid());
            if !has_parent {
                return Err(HostError::InvalidArgument);
            }
        }

        let mut spawned = self.clone_process_with_exit_signal(
            parent_tg,
            options.share_sighand,
            options.clear_sighand,
            exit_sig,
            blocked,
            thread,
            options.handles,
        )?;
        self.set_comm(spawned.task, &self.comm(parent_task));
        self.set_task_identity_flags(spawned.task, self.task_identity_flags(parent_task));
        let _ = self.set_cpu_affinity(spawned.task, self.cpu_affinity(parent_task));
        let _ = self.set_caps(spawned.task, self.caps(parent_task));
        self.set_task_credentials_by_handle(spawned.task, self.task_credentials(parent_owner));
        self.set_task_groups_by_handle(spawned.task, self.task_groups(parent_task));
        {
            let mut pt_guard = self.process_tree_lock.write();
            if options.clone_parent {
                let grandparent = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .map_or(Handle::INVALID, |l| l.parent);
                let (inherited_exit_sig, inherited_parent_task) = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .map_or((exit_sig, Handle::INVALID), |lc| {
                        (lc.exit_signal, lc.parent_task)
                    });
                let target_parent =
                    if grandparent.is_valid() && self.is_alive_locked(&pt_guard, grandparent) {
                        grandparent
                    } else {
                        self.find_reaper_locked(&pt_guard, parent_tg, grandparent)
                    };
                if target_parent.is_valid() && target_parent != parent_tg {
                    self.unlink_child_locked(&mut pt_guard, parent_tg, spawned.thread_group);
                    if let Some(child_links) = self.tg_tree.write_with(
                        &mut pt_guard,
                        &self.thread_groups,
                        spawned.thread_group,
                    ) {
                        child_links.parent = target_parent;
                    }
                    self.append_child_locked(&mut pt_guard, target_parent, spawned.thread_group);
                }
                if let Some(lc) = self.tg_lifecycle.write_with(
                    &mut pt_guard,
                    &self.thread_groups,
                    spawned.thread_group,
                ) {
                    lc.parent_task = inherited_parent_task;
                    lc.exit_signal = inherited_exit_sig;
                }
            } else if let Some(lc) = self.tg_lifecycle.write_with(
                &mut pt_guard,
                &self.thread_groups,
                spawned.thread_group,
            ) {
                lc.parent_task = parent_task;
            }
        }

        *self.general_regs_mut(&mut spawned.owner) = child_regs;
        *self.fp_state_mut(&mut spawned.owner) = child_fp;
        self.set_fp_ext_state(&mut spawned.owner, child_fp_ext);
        {
            let priv_st = self.private_state_mut(&mut spawned.owner);
            priv_st.clear_child_tid = options.clear_child_tid;
            priv_st.set_child_tid = options.set_child_tid;
            // Per Linux fork(2): child does NOT inherit parent's robust futex list.
            priv_st.robust_list_head = 0;
            priv_st.robust_list_len = 0;
            priv_st.sigaltstack_sp = parent_altstack.sp;
            priv_st.sigaltstack_size = parent_altstack.size;
            priv_st.sigaltstack_flags = parent_altstack.flags;
        }

        Ok(spawned)
    }

    /// Initiate group exit (`exit_group` or fatal signal) with an explicit
    /// Linux [`ExitStatus`] (`Normal(code)` or `Signaled { signo, core_dumped }`),
    /// recording the encoded `wstatus` and waking all sibling tasks in `tg`
    /// blocked in interruptible waits.
    pub fn initiate_group_exit_status(&self, tg: Handle<ThreadGroup>, status: ExitStatus) {
        let wstatus = status.to_wstatus();
        let raw_exit_code = match status {
            ExitStatus::Normal(c) => c,
            ExitStatus::Signaled { signo, .. } => signo,
            ExitStatus::RawWstatus(raw) => raw,
        };
        {
            let mut pt_guard = self.process_tree_lock.write();
            if let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
                && lc.wait_status_explicit == 0
            {
                lc.wait_status = wstatus;
                lc.wait_status_explicit = 1;
            }
        }
        self.initiate_group_exit(tg, raw_exit_code);
    }

    /// Exit a task cleanly with an explicit Linux [`ExitStatus`].
    ///
    /// - **Non-last thread in `ThreadGroup`:** clears `clear_child_tid` (returned
    ///   in [`ExitTaskResult`] so the caller writes `0` + wakes 1 futex waiter),
    ///   drains task-directed signals, detaches from `ThreadGroup`, and wakes any
    ///   group-exit waiter if `exit_group` is in progress.
    /// - **Last thread in `ThreadGroup`:** transitions `ThreadGroup` to
    ///   `PROC_STATE_ZOMBIE` with encoded Linux `wstatus`, reparents any
    ///   surviving children to the nearest alive child subreaper ancestor or
    ///   `init` (`pid 1`) under `LockLevel::ProcessTree`, wakes the parent's
    ///   (and any reparent-target's) `child_wait_queue`, and queues `exit_signal`
    ///   (`SIGCHLD`) to the parent!
    pub fn exit_task_with_status(
        &self,
        mut owner: PrivateOwner<Task>,
        status: ExitStatus,
        thread: &RegisteredThread,
    ) -> ExitTaskResult {
        // RAII guard ensures STW cannot return `WorldStoppedGuard` while this
        // exiting task is still mutating `ProcessTree`, `ThreadGroupSignal`,
        // `WaitQueue`, table frees, or `SIGCHLD` delivery. Incremented with
        // `SeqCst` BEFORE `TASK_FLAG_EXITING` is published so STW's scan of
        // `alive_tasks()` -> `exiting_in_flight()` can never miss an in-flight exit.
        struct ExitingInFlightGuard<'a>(&'a TaskTables);
        impl Drop for ExitingInFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.exiting_in_flight.fetch_sub(1, Ordering::SeqCst);
                self.0.notify_stw_progress();
            }
        }
        self.exiting_in_flight.fetch_add(1, Ordering::SeqCst);
        let _exit_guard = ExitingInFlightGuard(self);

        let task = owner.handle();
        let (clear_child_tid, robust_list_head, robust_list_len) = {
            let st = self.private_state_mut(&mut owner);
            let cct = st.clear_child_tid;
            st.clear_child_tid = 0;
            (cct, st.robust_list_head, st.robust_list_len)
        };

        let Some(meta) = self.task_meta(thread, task) else {
            owner.unbind(&self.task_ownership, &self.tasks);
            self.waiters.unbind_task(task);
            self.clear_task_groups(task);
            return ExitTaskResult {
                task,
                thread_group: Handle::INVALID,
                tid: 0,
                tgid: 0,
                clear_child_tid,
                robust_list_head,
                robust_list_len,
                was_last_in_group: false,
                wait_status: status.to_wstatus(),
                group_exited: false,
                orphaned_pgrp_signaled: false,
                exitkill_signaled: Vec::new(),
                pdeathsig_signaled: Vec::new(),
            };
        };
        let tg = meta.thread_group;
        let tid = meta.tid;
        let tgid = meta.tgid;

        let unblocked = !self.blocked_mask(&owner).0;

        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            let code_val = match status {
                ExitStatus::Normal(c) => c,
                ExitStatus::Signaled { signo, .. } => signo,
                ExitStatus::RawWstatus(raw) => raw,
            };
            a.exit_code.store(code_val, Ordering::Release);
            a.ptrace_resume_sig.store(0, Ordering::Release);
            a.state_flags.store(TASK_FLAG_EXITING, Ordering::SeqCst);
        }

        owner.unbind(&self.task_ownership, &self.tasks);
        self.waiters.unbind_task(task);
        self.remove_tid_index(tid);
        self.clear_task_groups(task);

        let mut items_to_free = Vec::new();
        let mut parent_sig_notify: Option<(Handle<ThreadGroup>, i32, SigInfo)> = None;
        let mut parent_stop_notify: Option<(Handle<ThreadGroup>, u32, i32)> = None;
        let mut reparent_sig_notify: Option<(Handle<ThreadGroup>, i32, SigInfo)> = None;
        let mut orphaned_pgrps_to_kill: Vec<u32> = Vec::new();
        let mut final_wstatus = status.to_wstatus();
        let mut group_exited = false;
        let mut auto_reap_wqs = (Handle::INVALID, Handle::INVALID);
        let mut auto_reap_sh = Handle::INVALID;
        let mut auto_reaped = false;
        let mut ptrace_exit_tracees: Vec<(Handle<ThreadGroup>, bool)> = Vec::new();
        let mut pdeathsig_children: Vec<Handle<ThreadGroup>> = Vec::new();

        let last_in_group = {
            let mut pt_guard = self.process_tree_lock.write();

            // Step 1: Drain task-directed signals, decide group-stop participation, and
            // unlink task from ThreadGroup under ProcessTree (70) -> ThreadGroupSignal (80),
            // then drop ThreadGroupSignal!
            let (remaining, group_exiting_status, stop_completed_sig) =
                if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
                    if let Ok(mut pending) = self
                        .task_pending
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
                        .copied()
                    {
                        while let Some(item) = pending.items.pop_front_container(
                            &mut tg_guard,
                            &self.si_owner,
                            &self.signal_items,
                            &self.si_links,
                        ) {
                            items_to_free.push(item);
                        }
                        pending.pending_std = 0;
                        pending.pending_rt = 0;
                        pending.rt_count = 0;
                        pending.std_info_mask = 0;
                        *self.task_pending.write(
                            &mut tg_guard,
                            &self.task_tg_owner,
                            &self.tasks,
                            task,
                        ) = pending;
                    }

                    let was_stop_pending = if let Ok(&flags) = self
                        .task_stop_pending
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
                    {
                        if flags != 0 {
                            *self.task_stop_pending.write(
                                &mut tg_guard,
                                &self.task_tg_owner,
                                &self.tasks,
                                task,
                            ) = 0;
                        }
                        (flags & TASK_STOP_PENDING) != 0
                    } else {
                        false
                    };

                    let mut list = *tg_guard.read(&self.tg_tasks);
                    if self.task_tg_owner.owner_of(&self.tasks, task) == Some(tg) {
                        self.retire_task_cpu(task, tg);
                        list.remove_container(
                            &mut tg_guard,
                            &self.task_tg_owner,
                            &self.tasks,
                            &self.task_tg_links,
                            task,
                        );
                    }
                    *tg_guard.write(&self.tg_tasks) = list;

                    let remaining = list.len();
                    if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                        a.live_tasks.store(remaining, Ordering::Release);
                    }
                    let mut stop_completed_sig = None;
                    if remaining > 0 && was_stop_pending {
                        let st = tg_guard.write(&self.tg_sig_state);
                        if st.stopped & GROUP_STOPPED != 0
                            && st.exiting == 0
                            && !st.exec_task.is_valid()
                        {
                            let left = st.stopped >> GROUP_STOP_COUNT_SHIFT;
                            if left > 0 {
                                st.stopped -= 1 << GROUP_STOP_COUNT_SHIFT;
                                if left == 1 {
                                    stop_completed_sig = Some(st.stop_signal);
                                }
                            }
                        }
                    }
                    let sig_st = *tg_guard.read(&self.tg_sig_state);
                    let group_st = if sig_st.exiting != 0 {
                        Some(sig_st.exit_status)
                    } else {
                        // Linux `exit_signals`: a group signal this thread was offered and has
                        // not taken goes to another sleeper. A sender holds the same lock.
                        let stranded = sig_st.pending.pending_mask().0 & unblocked;
                        self.offer_group_pending(&tg_guard, task, stranded);
                        None
                    };
                    (remaining, group_st, stop_completed_sig)
                } else {
                    (0, None, None)
                };
            // Note: `tg_guard` (LockLevel::ThreadGroupSignal) is now DROPPED.
            // We hold ONLY LockLevel::ProcessTree (70).

            // Wake any group-exit / `execve` de-threading waiter unconditionally
            // whenever a thread leaves this group so `wait_for_group_threads_exit`
            // never misses a transition to `target_remaining`!
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
                && lc.group_exit_wait_queue.is_valid()
            {
                let mut dummy_def = DeferredList::new();
                let _ = self
                    .wait_table
                    .notify(lc.group_exit_wait_queue, 1, thread, &mut dummy_def);
            }

            if remaining == 0 {
                // Collect process groups that could become newly orphaned by this exit
                // (our own pgrp and the pgrps of any alive children) BEFORE marking `tg`
                // zombie and reparenting its children.
                let mut non_orphaned_before: Vec<u32> = Vec::new();
                if let Some(ex_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .copied()
                {
                    let mut consider = |pgid: u32| {
                        if pgid != 0
                            && !non_orphaned_before.contains(&pgid)
                            && !self.is_orphaned_pgrp_locked(&pt_guard, pgid)
                        {
                            non_orphaned_before.push(pgid);
                        }
                    };
                    consider(ex_links.pgid);
                    let mut child = ex_links.children.head;
                    while child.is_valid() {
                        let Some(c_links) = self
                            .tg_tree
                            .read_with(&pt_guard, &self.thread_groups, child)
                            .copied()
                        else {
                            break;
                        };
                        if self.is_alive_locked(&pt_guard, child) {
                            consider(c_links.pgid);
                            if let Some(child_lc) =
                                self.tg_lifecycle
                                    .read_with(&pt_guard, &self.thread_groups, child)
                                && (child_lc.parent_task == task
                                    || !child_lc.parent_task.is_valid())
                            {
                                pdeathsig_children.push(child);
                            }
                        }
                        child = c_links.sibling_links.next;
                    }
                }

                // Transition ThreadGroup to ZOMBIE and record final Linux wstatus.
                let mut exit_signal = SIGCHLD;
                if let Some(lc) =
                    self.tg_lifecycle
                        .write_with(&mut pt_guard, &self.thread_groups, tg)
                {
                    // Linux `do_group_exit`: the first recorded group status is the
                    // process's, whatever its last thread exits with.
                    group_exited = lc.wait_status_explicit != 0 || group_exiting_status.is_some();
                    if lc.wait_status_explicit != 0 {
                        final_wstatus = lc.wait_status;
                    } else if let Some(group_status) = group_exiting_status {
                        final_wstatus = group_exit_wstatus(group_status);
                        lc.wait_status = final_wstatus;
                    } else {
                        final_wstatus = status.to_wstatus();
                        lc.wait_status = final_wstatus;
                    }
                    lc.state = PROC_STATE_ZOMBIE;
                    lc.wait_event_flags = 0;
                    exit_signal = lc.exit_signal;
                }

                // Reparent any surviving children of `tg` to nearest alive subreaper or init.
                if let Some((reaper_tg, zombie_child_tgid, zombie_child_wstatus, zombie_exit_sig)) =
                    self.reparent_children_locked(&mut pt_guard, tg)
                {
                    // At least one reparented child was already a zombie: notify the new parent!
                    if let Some(reaper_lc) = self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, reaper_tg)
                        .copied()
                        && reaper_lc.child_wait_queue.is_valid()
                    {
                        let mut dummy_def = DeferredList::new();
                        let _ = self.wait_table.notify(
                            reaper_lc.child_wait_queue,
                            1,
                            thread,
                            &mut dummy_def,
                        );
                    }
                    if zombie_exit_sig > 0 {
                        let (code, st) =
                            ExitStatus::RawWstatus(zombie_child_wstatus).sigchld_code_and_status();
                        let info = make_sigchld_info(zombie_exit_sig, zombie_child_tgid, code, st);
                        reparent_sig_notify = Some((reaper_tg, zombie_exit_sig, info));
                    }
                }

                // POSIX / Linux `kill_orphaned_pgrp`: any candidate pgrp that was NOT
                // orphaned before this exit, IS orphaned now, and has at least one stopped
                // live member must receive `SIGHUP` followed by `SIGCONT` (sent once
                // `ProcessTree` is released).
                for pgid in non_orphaned_before {
                    if self.is_orphaned_pgrp_locked(&pt_guard, pgid)
                        && self.pgrp_has_stopped_member_locked(&pt_guard, pgid)
                    {
                        orphaned_pgrps_to_kill.push(pgid);
                    }
                }

                // Notify our own parent's `child_wait_queue` (LockLevel::WaitQueue = 150 > 70)
                // and schedule `exit_signal` (`SIGCHLD`) delivery once ProcessTree lock drops.
                let parent_tg = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .map_or(Handle::INVALID, |l| l.parent);
                let tracer_tg = self.ptrace_tracer(tg);
                let is_traced = tracer_tg.is_valid();

                // POSIX.1-2001 / Linux `do_notify_parent`: if parent ignores `SIGCHLD`
                // (`SIG_IGN`) or set `SA_NOCLDWAIT` (and child is not traced and uses
                // `SIGCHLD`), auto-reap immediately without adding child CPU time to
                // parent's `RUSAGE_CHILDREN`. `SIG_IGN` also suppresses `SIGCHLD`,
                // whereas `SA_NOCLDWAIT` with a non-`SIG_IGN` handler still delivers
                // `SIGCHLD`.
                let parent_sigchld = if parent_tg.is_valid() && !is_traced && exit_signal == SIGCHLD
                {
                    self.sigaction(parent_tg, SIGCHLD, None, thread).ok()
                } else {
                    None
                };
                let sigchld_ignored = parent_sigchld.is_some_and(|act| act.handler == SIG_IGN);
                let should_auto_reap = parent_sigchld
                    .is_some_and(|act| act.handler == SIG_IGN || (act.flags & SA_NOCLDWAIT) != 0);

                if should_auto_reap {
                    if let Some(lc_mut) =
                        self.tg_lifecycle
                            .write_with(&mut pt_guard, &self.thread_groups, tg)
                    {
                        lc_mut.state = PROC_STATE_REAPED;
                        auto_reap_wqs = (lc_mut.child_wait_queue, lc_mut.group_exit_wait_queue);
                        lc_mut.child_wait_queue = Handle::INVALID;
                        lc_mut.group_exit_wait_queue = Handle::INVALID;
                    }
                    self.unlink_child_locked(&mut pt_guard, parent_tg, tg);
                    if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
                        let mut pending = tg_guard.read(&self.tg_sig_state).pending;
                        while let Some(item) = pending.items.pop_front_container(
                            &mut tg_guard,
                            &self.si_owner,
                            &self.signal_items,
                            &self.si_links,
                        ) {
                            items_to_free.push(item);
                        }
                        let st = tg_guard.write(&self.tg_sig_state);
                        st.pending = PendingSignalQueue::zeroed();
                        auto_reap_sh = st.signal_handlers;
                        st.signal_handlers = Handle::INVALID;
                    }
                    auto_reaped = true;
                }

                if parent_tg.is_valid() {
                    if let Some(parent_lc) = self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, parent_tg)
                        .copied()
                        && parent_lc.child_wait_queue.is_valid()
                    {
                        let mut dummy_def = DeferredList::new();
                        let _ = self.wait_table.notify(
                            parent_lc.child_wait_queue,
                            1,
                            thread,
                            &mut dummy_def,
                        );
                    }
                    if (!auto_reaped || !sigchld_ignored) && exit_signal > 0 {
                        let (code, st) =
                            ExitStatus::RawWstatus(final_wstatus).sigchld_code_and_status();
                        let info = make_sigchld_info(exit_signal, tgid, code, st);
                        parent_sig_notify = Some((parent_tg, exit_signal, info));
                    }
                }
                if is_traced && tracer_tg != parent_tg {
                    let _ = self.notify_parent_wait_queue_locked(&pt_guard, tracer_tg, thread);
                }

                // Detach any tracees that `tg` was tracing.
                {
                    let mut pmap = self.ptrace.write().unwrap();
                    let to_detach: Vec<(Handle<ThreadGroup>, bool)> = pmap
                        .iter()
                        .filter(|(_, st)| st.tracer == tg)
                        .map(|(&child_tg, st)| (child_tg, (st.options & PTRACE_O_EXITKILL) != 0))
                        .collect();
                    for &(child_tg, _) in &to_detach {
                        pmap.remove(&child_tg);
                    }
                    ptrace_exit_tracees = to_detach;
                }
                true
            } else {
                // Linux `PR_SET_PDEATHSIG` triggers when the parent thread exits, even if
                // sibling threads remain in the parent thread group.
                if let Some(ex_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .copied()
                {
                    let mut child = ex_links.children.head;
                    while child.is_valid() {
                        let Some(c_links) = self
                            .tg_tree
                            .read_with(&pt_guard, &self.thread_groups, child)
                            .copied()
                        else {
                            break;
                        };
                        if self.is_alive_locked(&pt_guard, child)
                            && let Some(child_lc) = self.tg_lifecycle.write_with(
                                &mut pt_guard,
                                &self.thread_groups,
                                child,
                            )
                            && child_lc.parent_task == task
                        {
                            child_lc.parent_task = Handle::INVALID;
                            pdeathsig_children.push(child);
                        }
                        child = c_links.sibling_links.next;
                    }
                }
                if let Some(stop_sig) = stop_completed_sig {
                    parent_stop_notify =
                        self.record_group_stop_report_locked(&mut pt_guard, tg, stop_sig, thread);
                }
                false
            }
        };

        // Free drained task-directed SignalQueueItems and task row with 0 locks held.
        for item in items_to_free {
            let _ = self.signal_items.free(thread, item);
        }
        self.remove_fp_ext_state_by_handle(task);
        let _ = self.tasks.free(thread, task);

        if auto_reaped {
            if auto_reap_wqs.0.is_valid() {
                let _ = self.wait_table.destroy_queue(auto_reap_wqs.0, thread);
            }
            if auto_reap_wqs.1.is_valid() {
                let _ = self.wait_table.destroy_queue(auto_reap_wqs.1, thread);
            }
            if auto_reap_sh.is_valid() {
                let mut def = DeferredList::new();
                let _ = self.dec_signal_handlers_ref_deferred(auto_reap_sh, thread, &mut def);
                self.drain_deferred_list(&mut def, thread, |_| {});
            }
            self.remove_tgid_index(tgid);
            self.ptrace.write().unwrap().remove(&tg);
            let _ = self.thread_groups.free(thread, tg);
        }

        // Queue `SIGCHLD` (or configured `exit_signal`) with 0 locks held.
        if let Some((reaper_tg, sig, info)) = reparent_sig_notify {
            let _ = self.queue_group_signal(reaper_tg, sig, info, thread);
        }
        if let Some((parent_tg, sig, info)) = parent_sig_notify {
            let _ = self.queue_group_signal(parent_tg, sig, info, thread);
        }
        if let Some((parent_tg, child_tgid, stop_sig)) = parent_stop_notify
            && !self.parent_has_nocldstop(parent_tg, thread)
        {
            let info = make_sigchld_info(SIGCHLD, child_tgid, CLD_STOPPED, stop_sig);
            let _ = self.queue_group_signal(parent_tg, SIGCHLD, info, thread);
        }
        let orphaned_pgrp_signaled = !orphaned_pgrps_to_kill.is_empty();
        for pgid in orphaned_pgrps_to_kill {
            self.kill_orphaned_pgrp(pgid, thread);
        }
        // Handle tracees whose tracer (`tg`) just exited.
        let mut exitkill_signaled = Vec::new();
        for (tracee_tg, exitkill) in ptrace_exit_tracees {
            if exitkill {
                let _ = self.queue_group_signal(tracee_tg, SIGKILL, SigInfo::default(), thread);
                exitkill_signaled.push(tracee_tg);
            }
            self.ptrace_resume_group(tracee_tg);
        }
        // Deliver configured `PR_SET_PDEATHSIG` signals to surviving children of this task.
        let mut pdeathsig_signaled = Vec::new();
        for child_tg in pdeathsig_children {
            let Some(members) = self.thread_group_tasks(child_tg) else {
                continue;
            };
            let mut sent_sigs: Vec<i32> = Vec::new();
            for member in members {
                let sig = self.pdeathsig(member);
                if sig > 0 && !sent_sigs.contains(&sig) {
                    sent_sigs.push(sig);
                }
            }
            let mut queued_any = false;
            for sig in sent_sigs {
                let info = SigInfo {
                    signo: sig,
                    code: SI_KERNEL,
                    ..SigInfo::default()
                };
                if self.queue_group_signal(child_tg, sig, info, thread).is_ok() {
                    queued_any = true;
                }
            }
            if queued_any {
                pdeathsig_signaled.push(child_tg);
            }
        }

        ExitTaskResult {
            task,
            thread_group: tg,
            tid,
            tgid,
            clear_child_tid,
            robust_list_head,
            robust_list_len,
            was_last_in_group: last_in_group,
            wait_status: final_wstatus,
            group_exited,
            orphaned_pgrp_signaled,
            exitkill_signaled,
            pdeathsig_signaled,
        }
    }

    /// Reparent all children of exiting `tg` to the nearest alive subreaper
    /// ancestor or `init` (`pid 1`) while holding `LockLevel::ProcessTree`.
    ///
    /// If any reparented child is already a zombie and a valid new parent exists,
    /// returns `Some((new_parent, zombie_tgid, zombie_wstatus, zombie_exit_signal))`.
    fn reparent_children_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        exiting_tg: Handle<ThreadGroup>,
    ) -> Option<(Handle<ThreadGroup>, u32, i32, i32)> {
        let exiting_links = *self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, exiting_tg)?;
        if exiting_links.children.is_empty() {
            return None;
        }

        // Find target reaper: walk ancestors looking for an alive child subreaper;
        // otherwise fall back to `init_tg` (PID 1) if alive and distinct from `exiting_tg`.
        let new_parent = self.find_reaper_locked(pt_guard, exiting_tg, exiting_links.parent);

        // Detach entire child list from `exiting_tg`.
        let first_child = exiting_links.children.head;
        if let Some(ex) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, exiting_tg)
        {
            ex.children = ListHead::empty();
        }

        let mut reparented_zombie: Option<(u32, i32, i32)> = None;
        let mut cur = first_child;
        while cur.is_valid() {
            let next = self
                .tg_tree
                .read_with(pt_guard, &self.thread_groups, cur)
                .map_or(Handle::INVALID, |l| l.sibling_links.next);

            if let Some(child_links) = self.tg_tree.write_with(pt_guard, &self.thread_groups, cur) {
                child_links.parent = new_parent;
                child_links.sibling_links = ListLinks::unlinked();
            }
            // Linux `reparent_leader`: the new parent waits for it as for any child.
            if let Some(lc) = self
                .tg_lifecycle
                .write_with(pt_guard, &self.thread_groups, cur)
            {
                lc.exit_signal = SIGCHLD;
                lc.parent_task = Handle::INVALID;
            }

            if new_parent.is_valid() {
                self.append_child_locked(pt_guard, new_parent, cur);
                if let Some(child_lc) =
                    self.tg_lifecycle
                        .read_with(pt_guard, &self.thread_groups, cur)
                    && child_lc.state == PROC_STATE_ZOMBIE
                    && (reparented_zombie.is_none()
                        || reparented_zombie.is_some_and(|(_, _, sig)| sig == 0))
                {
                    reparented_zombie =
                        Some((child_lc.tgid, child_lc.wait_status, child_lc.exit_signal));
                }
            }

            cur = next;
        }

        if new_parent.is_valid()
            && let Some((ztgid, zwstatus, zsig)) = reparented_zombie
        {
            Some((new_parent, ztgid, zwstatus, zsig))
        } else {
            None
        }
    }

    fn find_reaper_locked(
        &self,
        pt_guard: &GlobalWriteGuard<'_>,
        exiting_tg: Handle<ThreadGroup>,
        mut cur: Handle<ThreadGroup>,
    ) -> Handle<ThreadGroup> {
        let mut hops = 0usize;
        while cur.is_valid() && cur != exiting_tg && hops < 1024 {
            hops += 1;
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(pt_guard, &self.thread_groups, cur)
                && lc.state == PROC_STATE_ALIVE
                && lc.is_child_subreaper != 0
            {
                return cur;
            }
            cur = self
                .tg_tree
                .read_with(pt_guard, &self.thread_groups, cur)
                .map_or(Handle::INVALID, |l| l.parent);
        }

        let init = self.init_thread_group();
        if init.is_valid()
            && init != exiting_tg
            && let Some(lc) = self
                .tg_lifecycle
                .read_with(pt_guard, &self.thread_groups, init)
            && lc.state == PROC_STATE_ALIVE
        {
            return init;
        }
        Handle::INVALID
    }

    pub(crate) fn append_child_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        parent_tg: Handle<ThreadGroup>,
        child_tg: Handle<ThreadGroup>,
    ) {
        let Some(parent_links) = self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, parent_tg)
            .copied()
        else {
            return;
        };
        let mut children = parent_links.children;
        let old_tail = children.tail;
        if let Some(c) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, child_tg)
        {
            c.sibling_links.prev = old_tail;
            c.sibling_links.next = Handle::INVALID;
        }
        if old_tail.is_valid() {
            if let Some(t) = self
                .tg_tree
                .write_with(pt_guard, &self.thread_groups, old_tail)
            {
                t.sibling_links.next = child_tg;
            }
        } else {
            children.head = child_tg;
        }
        children.tail = child_tg;
        children.len += 1;
        if let Some(p) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, parent_tg)
        {
            p.children = children;
        }
    }

    pub(crate) fn unlink_child_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        parent_tg: Handle<ThreadGroup>,
        child_tg: Handle<ThreadGroup>,
    ) {
        let Some(child_links) = self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, child_tg)
            .copied()
        else {
            return;
        };
        if !parent_tg.is_valid() {
            return;
        }
        let Some(parent_links) = self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, parent_tg)
            .copied()
        else {
            return;
        };

        let mut children = parent_links.children;
        let prev = child_links.sibling_links.prev;
        let next = child_links.sibling_links.next;
        if prev.is_valid() {
            if let Some(p) = self.tg_tree.write_with(pt_guard, &self.thread_groups, prev) {
                p.sibling_links.next = next;
            }
        } else if children.head == child_tg {
            children.head = next;
        }
        if next.is_valid() {
            if let Some(n) = self.tg_tree.write_with(pt_guard, &self.thread_groups, next) {
                n.sibling_links.prev = prev;
            }
        } else if children.tail == child_tg {
            children.tail = prev;
        }
        children.len = children.len.saturating_sub(1);

        if let Some(p) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, parent_tg)
        {
            p.children = children;
        }
        if let Some(c) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, child_tg)
        {
            c.parent = Handle::INVALID;
            c.sibling_links = ListLinks::unlinked();
        }
    }

    /// Ensure `tg` has a live `child_wait_queue` for `wait4`/`waitpid` blocking.
    fn ensure_child_wait_queue(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        {
            let pt_guard = self.process_tree_lock.read();
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                && lc.child_wait_queue.is_valid()
            {
                return Ok(lc.child_wait_queue);
            }
        }
        // Allocate outside ProcessTree lock.
        let fresh = self.wait_table.create_queue(thread)?;
        let installed = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
            else {
                drop(pt_guard);
                let _ = self.wait_table.destroy_queue(fresh, thread);
                return Err(HostError::NotFound);
            };
            if lc.child_wait_queue.is_valid() {
                lc.child_wait_queue
            } else {
                lc.child_wait_queue = fresh;
                fresh
            }
        };
        if installed != fresh {
            let _ = self.wait_table.destroy_queue(fresh, thread);
        }
        Ok(installed)
    }

    /// Ensure `tg` has a live `group_exit_wait_queue` (for waiting on sibling
    /// threads to finish exiting during `exit_group` / `execve` de-thread).
    pub fn ensure_group_exit_wait_queue(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        {
            let pt_guard = self.process_tree_lock.read();
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                && lc.group_exit_wait_queue.is_valid()
            {
                return Ok(lc.group_exit_wait_queue);
            }
        }
        let fresh = self.wait_table.create_queue(thread)?;
        let installed = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
            else {
                drop(pt_guard);
                let _ = self.wait_table.destroy_queue(fresh, thread);
                return Err(HostError::NotFound);
            };
            if lc.group_exit_wait_queue.is_valid() {
                lc.group_exit_wait_queue
            } else {
                lc.group_exit_wait_queue = fresh;
                fresh
            }
        };
        if installed != fresh {
            let _ = self.wait_table.destroy_queue(fresh, thread);
        }
        Ok(installed)
    }

    /// Wait until the number of live tasks in the caller's thread group drops
    /// to at most `target_remaining` (e.g., `1` when waiting for all sibling
    /// threads to exit during `exit_group` or `execve` de-threading).
    pub fn wait_for_group_threads_exit(
        &self,
        owner: &PrivateOwner<Task>,
        target_remaining: u32,
        thread: &mut RegisteredThread,
    ) -> Result<WaitResult, HostError> {
        let task = owner.handle();
        let meta = self.task_meta(thread, task).ok_or(HostError::NotFound)?;
        let tg = meta.thread_group;
        if self
            .thread_group_live_tasks(tg)
            .is_none_or(|n| n <= target_remaining)
        {
            return Ok(WaitResult::Woken);
        }
        let wq = self.ensure_group_exit_wait_queue(tg, thread)?;
        self.wait_on_queue(owner, thread, wq, 0, 0, WaitKind::Short, None, || {
            self.thread_group_live_tasks(tg)
                .is_none_or(|n| n <= target_remaining)
        })
    }

    /// Linux `wait4` / `waitpid` (`wait_for_child`).
    ///
    /// # `pid` selector
    /// - `pid > 0`: specific child whose `pid == pid as u32`.
    /// - `pid == -1`: any child of the caller's thread group.
    /// - `pid == 0`: any child whose `pgid` equals the caller's `pgid`.
    /// - `pid < -1`: any child whose `pgid == pid.unsigned_abs()`.
    ///
    /// # `options`
    /// Supports [`WNOHANG`], [`WUNTRACED`]/[`WSTOPPED`], [`WCONTINUED`], and [`WNOWAIT`].
    ///
    /// # Return Value
    /// - `Ok(Some(WaitChildResult { pid, wstatus }))`: reaped a zombie child (or
    ///   reported a stopped/continued child).
    /// - `Ok(None)`: `WNOHANG` was set and matching child(ren) exist but none
    ///   currently have a reportable state change.
    /// - `Err(WaitChildError::Errno(Errno::ECHILD))`: no matching child exists.
    /// - `Err(WaitChildError::InterruptedBySignal)` / `InterruptedForStop`:
    ///   blocking wait interrupted cleanly via [`WaitKind::Interruptible`].
    pub fn wait_for_child(
        &self,
        owner: &PrivateOwner<Task>,
        pid: i32,
        options: u32,
        thread: &mut RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<Option<WaitChildResult>, WaitChildError> {
        if (options & !WAIT4_VALID_OPTIONS) != 0 {
            return Err(WaitChildError::Errno(Errno::EINVAL));
        }

        let parent_task = owner.handle();
        let meta = self
            .task_meta(thread, parent_task)
            .ok_or(WaitChildError::Errno(Errno::ESRCH))?;
        let parent_tg = meta.thread_group;

        // Fast non-blocking path avoids allocating a child WaitQueue when a
        // child is already zombie / WNOHANG / ECHILD!
        if let Some(outcome) =
            self.try_wait_child_once(parent_tg, parent_task, pid, options, thread, deferred)?
        {
            return Ok(outcome);
        }

        // Blocking path: ensure child_wait_queue exists and attach this task.
        let wq = self
            .ensure_child_wait_queue(parent_tg, thread)
            .map_err(|_| WaitChildError::Errno(Errno::ENOMEM))?;
        let entry = self
            .wait_table
            .attach(wq, WakeKind::Task { task: parent_task }, 0, 0, thread)
            .map_err(|_| WaitChildError::Errno(Errno::ENOMEM))?;

        let outcome = loop {
            // Capture WaitTicket BEFORE scanning children under ProcessTree lock
            // so no child exit/stop/continue notification can be lost.
            let ticket = self.prepare_wait(parent_task);

            match self.try_wait_child_once(parent_tg, parent_task, pid, options, thread, deferred) {
                Ok(Some(found)) => break Ok(found),
                Ok(None) => {}
                Err(e) => break Err(e),
            }

            match self.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None) {
                WaitResult::Woken | WaitResult::TimedOut => continue,
                WaitResult::InterruptedBySignal => {
                    break Err(WaitChildError::InterruptedBySignal);
                }
                WaitResult::InterruptedByStop => {
                    break Err(WaitChildError::InterruptedForStop);
                }
            }
        };

        let _ = self.wait_table.detach(wq, entry, thread);
        outcome
    }

    /// Single non-blocking scan of `parent_tg`'s children under `LockLevel::ProcessTree`.
    ///
    /// Returns:
    /// - `Ok(Some(Some(res)))` -> matched & reaped/consumed a child event.
    /// - `Ok(Some(None))` -> `wnohang` was true and matching children exist (none ready).
    /// - `Ok(None)` -> `wnohang` is false and matching children exist (caller must block).
    /// - `Err(ECHILD)` -> no matching children exist.
    fn try_wait_child_once(
        &self,
        parent_tg: Handle<ThreadGroup>,
        caller: Handle<Task>,
        pid: i32,
        options: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<Option<Option<WaitChildResult>>, WaitChildError> {
        let wnohang = (options & WNOHANG) != 0;
        let wuntraced = (options & WUNTRACED) != 0;
        let wcontinued = (options & WCONTINUED) != 0;
        let wnowait = (options & WNOWAIT) != 0;
        enum FoundChild {
            ReapZombie {
                child_tg: Handle<ThreadGroup>,
                child_pid: u32,
                wstatus: i32,
            },
            EventOnly(WaitChildResult),
            NoHang,
            NeedBlock,
            NoMatchingChildren,
        }

        let mut items_to_free = Vec::new();
        let mut old_sh = Handle::INVALID;
        let mut child_wqs_to_destroy = (Handle::INVALID, Handle::INVALID);

        let found = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(parent_links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, parent_tg)
                .copied()
            else {
                return Err(WaitChildError::Errno(Errno::ESRCH));
            };
            let parent_pgid = parent_links.pgid;

            let mut any_matching = false;
            let mut result = FoundChild::NoMatchingChildren;

            let mut cur = parent_links.children.head;
            while cur.is_valid() {
                let Some(child_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, cur)
                    .copied()
                else {
                    break;
                };
                let next = child_links.sibling_links.next;
                let Some(child_lc) = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, cur)
                    .copied()
                else {
                    cur = next;
                    continue;
                };

                let matches = if pid > 0 {
                    child_lc.tgid == pid as u32
                } else if pid == -1 {
                    true
                } else if pid == 0 {
                    child_links.pgid == parent_pgid
                } else {
                    child_links.pgid == pid.unsigned_abs()
                };

                // Linux `eligible_child`: a "clone" child (exit signal not `SIGCHLD`)
                // only for `__WCLONE`, the others only without it; both for `__WALL`
                // or when traced by the caller (`p->ptrace`).
                let ptrace_st = self.ptrace_state(cur);
                let traced_by_me = ptrace_st.is_some_and(|st| st.tracer == parent_tg);
                let clone_child = child_lc.exit_signal != SIGCHLD;
                let matches = matches
                    && (traced_by_me
                        || options & WALL != 0
                        || clone_child == (options & WCLONE != 0))
                    && (options & WNOTHREAD == 0
                        || child_lc.parent_task == caller
                        || !child_lc.parent_task.is_valid()
                        || self.task_meta(thread, child_lc.parent_task).is_none());
                // A zombie is no candidate unless exits are waited for (Linux
                // `wait_task_zombie` without `WEXITED`), so it alone gives `ECHILD`.
                let exited = child_lc.state == PROC_STATE_ZOMBIE;
                if !matches || (exited && options & WSKIP_EXITED != 0) {
                    cur = next;
                    continue;
                }
                any_matching = true;

                // 1. Check zombie first.
                if exited {
                    if wnowait {
                        result = FoundChild::EventOnly(WaitChildResult {
                            pid: child_lc.tgid,
                            wstatus: child_lc.wait_status,
                            cpu: CpuTimes::default(),
                        });
                    } else {
                        // Mark reaped, unlink from parent, drain group signals under ProcessTree -> ThreadGroupSignal.
                        if let Some(lc_mut) =
                            self.tg_lifecycle
                                .write_with(&mut pt_guard, &self.thread_groups, cur)
                        {
                            lc_mut.state = PROC_STATE_REAPED;
                            child_wqs_to_destroy =
                                (lc_mut.child_wait_queue, lc_mut.group_exit_wait_queue);
                            lc_mut.child_wait_queue = Handle::INVALID;
                            lc_mut.group_exit_wait_queue = Handle::INVALID;
                        }
                        self.unlink_child_locked(&mut pt_guard, parent_tg, cur);

                        if let Some(mut tg_guard) =
                            self.tg_signal_lock.write(&self.thread_groups, cur)
                        {
                            let mut pending = tg_guard.read(&self.tg_sig_state).pending;
                            while let Some(item) = pending.items.pop_front_container(
                                &mut tg_guard,
                                &self.si_owner,
                                &self.signal_items,
                                &self.si_links,
                            ) {
                                items_to_free.push(item);
                            }
                            let st = tg_guard.write(&self.tg_sig_state);
                            st.pending = PendingSignalQueue::zeroed();
                            old_sh = st.signal_handlers;
                            st.signal_handlers = Handle::INVALID;
                        }

                        result = FoundChild::ReapZombie {
                            child_tg: cur,
                            child_pid: child_lc.tgid,
                            wstatus: child_lc.wait_status,
                        };
                    }
                    break;
                }

                // 2. Check job-control / ptrace stopped (implicit for tracees even without WUNTRACED).
                if (wuntraced || traced_by_me)
                    && (child_lc.wait_event_flags & WAIT_EVENT_STOPPED) != 0
                {
                    if !wnowait
                        && let Some(lc_mut) =
                            self.tg_lifecycle
                                .write_with(&mut pt_guard, &self.thread_groups, cur)
                    {
                        lc_mut.wait_event_flags &= !WAIT_EVENT_STOPPED;
                    }
                    let ev = ptrace_st.map_or(0, |st| st.stop_event);
                    let wstatus = wstatus_stopped(child_lc.stop_signal) | ((ev as i32) << 16);
                    result = FoundChild::EventOnly(WaitChildResult {
                        pid: child_lc.tgid,
                        wstatus,
                        cpu: CpuTimes::default(),
                    });
                    break;
                }

                // 3. Check job-control continued (WCONTINUED).
                if wcontinued && (child_lc.wait_event_flags & WAIT_EVENT_CONTINUED) != 0 {
                    if !wnowait
                        && let Some(lc_mut) =
                            self.tg_lifecycle
                                .write_with(&mut pt_guard, &self.thread_groups, cur)
                    {
                        lc_mut.wait_event_flags &= !WAIT_EVENT_CONTINUED;
                    }
                    result = FoundChild::EventOnly(WaitChildResult {
                        pid: child_lc.tgid,
                        wstatus: WSTATUS_CONTINUED,
                        cpu: CpuTimes::default(),
                    });
                    break;
                }

                cur = next;
            }

            // Also scan non-child tracees attached via `PTRACE_ATTACH` / `PTRACE_SEIZE`.
            if matches!(result, FoundChild::NoMatchingChildren) {
                let extra_tracees: Vec<(Handle<ThreadGroup>, PtraceState)> = self
                    .ptrace
                    .read()
                    .unwrap()
                    .iter()
                    .filter(|(_, st)| st.tracer == parent_tg)
                    .map(|(&tg, &st)| (tg, st))
                    .collect();
                for (tracee_tg, ptrace_st) in extra_tracees {
                    let Some(t_links) = self
                        .tg_tree
                        .read_with(&pt_guard, &self.thread_groups, tracee_tg)
                        .copied()
                    else {
                        continue;
                    };
                    if t_links.parent == parent_tg {
                        continue; // Already scanned above.
                    }
                    let Some(t_lc) = self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, tracee_tg)
                        .copied()
                    else {
                        continue;
                    };
                    let matches = if pid > 0 {
                        t_lc.tgid == pid as u32
                    } else if pid == -1 {
                        true
                    } else if pid == 0 {
                        t_links.pgid == parent_pgid
                    } else {
                        t_links.pgid == pid.unsigned_abs()
                    };
                    if !matches || t_lc.state == PROC_STATE_REAPED {
                        continue;
                    }
                    any_matching = true;
                    if (t_lc.wait_event_flags & WAIT_EVENT_STOPPED) != 0 {
                        if !wnowait
                            && let Some(lc_mut) = self.tg_lifecycle.write_with(
                                &mut pt_guard,
                                &self.thread_groups,
                                tracee_tg,
                            )
                        {
                            lc_mut.wait_event_flags &= !WAIT_EVENT_STOPPED;
                        }
                        let wstatus = wstatus_stopped(t_lc.stop_signal)
                            | ((ptrace_st.stop_event as i32) << 16);
                        result = FoundChild::EventOnly(WaitChildResult {
                            pid: t_lc.tgid,
                            wstatus,
                            cpu: CpuTimes::default(),
                        });
                        break;
                    }
                    if t_lc.state == PROC_STATE_ZOMBIE && options & WSKIP_EXITED == 0 {
                        if !wnowait {
                            self.ptrace.write().unwrap().remove(&tracee_tg);
                        }
                        result = FoundChild::EventOnly(WaitChildResult {
                            pid: t_lc.tgid,
                            wstatus: t_lc.wait_status,
                            cpu: CpuTimes::default(),
                        });
                        break;
                    }
                }
            }

            if matches!(result, FoundChild::NoMatchingChildren) && any_matching {
                result = if wnohang {
                    FoundChild::NoHang
                } else {
                    FoundChild::NeedBlock
                };
            }
            result
        };

        // Finish deferred cleanup and row frees outside ALL locks.
        match found {
            FoundChild::ReapZombie {
                child_tg,
                child_pid,
                wstatus,
            } => {
                for item in items_to_free {
                    let _ = self.signal_items.free(thread, item);
                }
                if child_wqs_to_destroy.0.is_valid() {
                    let _ = self
                        .wait_table
                        .destroy_queue(child_wqs_to_destroy.0, thread);
                }
                if child_wqs_to_destroy.1.is_valid() {
                    let _ = self
                        .wait_table
                        .destroy_queue(child_wqs_to_destroy.1, thread);
                }
                if old_sh.is_valid() {
                    let _ = self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred);
                }
                self.remove_tgid_index(child_pid);
                self.ptrace.write().unwrap().remove(&child_tg);
                let cpu = self.reap_child_cpu(parent_tg, child_tg);
                let _ = self.thread_groups.free(thread, child_tg);
                Ok(Some(Some(WaitChildResult {
                    pid: child_pid,
                    wstatus,
                    cpu,
                })))
            }
            FoundChild::EventOnly(res) => Ok(Some(Some(res))),
            FoundChild::NoHang => Ok(Some(None)),
            FoundChild::NeedBlock => Ok(None),
            FoundChild::NoMatchingChildren => Err(WaitChildError::Errno(Errno::ECHILD)),
        }
    }

    /// Record a job-control stop on `tg` (e.g., `SIGSTOP`/`SIGTSTP`), setting
    /// `WAIT_EVENT_STOPPED`, waking parent's `child_wait_queue`, and queuing
    /// `SIGCHLD` to parent (unless parent's `SIGCHLD` action sets `SA_NOCLDSTOP`).
    /// Does nothing when `tg` is already stopped.
    pub fn notify_group_stopped(
        &self,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        thread: &RegisteredThread,
    ) {
        let _ = self.enter_group_stop(tg, stop_sig, false, thread);
    }

    /// A thread of `tg` takes a default stop action for `stop_sig`. The first one
    /// stops the group ([`GroupStop::Started`]); the others join it. The parent is
    /// told once every thread has stopped (Linux `do_signal_stop`). With
    /// `dequeued`, a `SIGCONT` generated since the stop signal was dequeued
    /// cancels the stop ([`GroupStop::Cancelled`]). A group that is exiting or
    /// de-threading for `execve` does not stop.
    pub fn enter_group_stop(
        &self,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        dequeued: bool,
        thread: &RegisteredThread,
    ) -> GroupStop {
        self.group_stop_step(tg, stop_sig, dequeued, None, thread)
    }

    /// [`Self::enter_group_stop`] by `task`, a thread of `tg`: when it starts the
    /// stop, every other thread is marked `TASK_STOP_PENDING` and gets its
    /// synthetic `SIGSTOP` under the same hold of the signal lock, so a `SIGCONT`
    /// either precedes the stop or cancels all of it.
    pub fn enter_task_group_stop(
        &self,
        tg: Handle<ThreadGroup>,
        task: Handle<Task>,
        stop_sig: i32,
        dequeued: bool,
        thread: &RegisteredThread,
    ) -> GroupStop {
        self.group_stop_step(tg, stop_sig, dequeued, Some(task), thread)
    }

    fn record_group_stop_report_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        thread: &RegisteredThread,
    ) -> Option<(Handle<ThreadGroup>, u32, i32)> {
        let links = *self.tg_tree.read_with(pt_guard, &self.thread_groups, tg)?;
        let child_tgid = {
            let lc = self
                .tg_lifecycle
                .write_with(pt_guard, &self.thread_groups, tg)?;
            if lc.state != PROC_STATE_ALIVE {
                return None;
            }
            lc.stop_signal = stop_sig;
            lc.wait_event_flags =
                (lc.wait_event_flags & !WAIT_EVENT_CONTINUED) | WAIT_EVENT_STOPPED;
            lc.tgid
        };
        let tracer = self.ptrace_tracer(tg);
        let target = if tracer.is_valid() {
            tracer
        } else {
            links.parent
        };
        self.notify_parent_wait_queue_locked(pt_guard, target, thread)
            .then_some((target, child_tgid, stop_sig))
    }

    fn group_stop_step(
        &self,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        dequeued: bool,
        task: Option<Handle<Task>>,
        thread: &RegisteredThread,
    ) -> GroupStop {
        let one = 1 << GROUP_STOP_COUNT_SHIFT;
        let (outcome, notify) = {
            let mut pt_guard = self.process_tree_lock.write();
            if self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .is_none()
            {
                return GroupStop::Cancelled;
            }
            let (outcome, report, reported_sig) = {
                let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                    return GroupStop::Cancelled;
                };
                let (exiting, exec_active, stopped, cur_stop_sig) = {
                    let st = tg_guard.read(&self.tg_sig_state);
                    (
                        st.exiting,
                        st.exec_task.is_valid(),
                        st.stopped,
                        st.stop_signal,
                    )
                };
                if exiting != 0 || exec_active {
                    return GroupStop::Cancelled;
                }
                if stopped & GROUP_STOPPED != 0 {
                    let counted = if let Some(t) = task {
                        if let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                            &tg_guard,
                            &self.task_tg_owner,
                            &self.tasks,
                            t,
                        ) {
                            if (flags & TASK_STOP_PENDING) != 0 {
                                // Clear only `TASK_STOP_PENDING`: if the sibling joined the
                                // active stop without first dequeuing its synthetic `SIGSTOP`,
                                // `TASK_STOP_SYNTH_SIGSTOP` must stay set so a later
                                // `PTRACE_CONT` / `PTRACE_DETACH` still discards it.
                                *self.task_stop_pending.write(
                                    &mut tg_guard,
                                    &self.task_tg_owner,
                                    &self.tasks,
                                    t,
                                ) = flags & !TASK_STOP_PENDING;
                            }
                            (flags & TASK_STOP_PENDING) != 0
                        } else {
                            false
                        }
                    } else {
                        true
                    };
                    let report = if counted {
                        let st = tg_guard.write(&self.tg_sig_state);
                        let left = st.stopped >> GROUP_STOP_COUNT_SHIFT;
                        if left > 0 {
                            st.stopped -= one;
                        }
                        left == 1
                    } else {
                        false
                    };
                    (GroupStop::Joined, report, cur_stop_sig)
                } else if dequeued && stopped & GROUP_STOP_DEQUEUED == 0 {
                    return GroupStop::Cancelled;
                } else {
                    let others = if let Some(t) = task {
                        self.stop_other_threads_locked(&mut tg_guard, t)
                    } else {
                        tg_guard.read(&self.tg_tasks).len().saturating_sub(1)
                    };
                    if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                        a.stop_task
                            .store(task.unwrap_or(Handle::INVALID), Ordering::Release);
                    }
                    let st = tg_guard.write(&self.tg_sig_state);
                    st.stopped = GROUP_STOPPED | (others << GROUP_STOP_COUNT_SHIFT);
                    st.stop_signal = stop_sig;
                    st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
                    (GroupStop::Started, others == 0, stop_sig)
                }
            };
            if !report {
                return outcome;
            }
            let notify =
                self.record_group_stop_report_locked(&mut pt_guard, tg, reported_sig, thread);
            (outcome, notify)
        };

        if let Some((parent_tg, child_tgid, reported_sig)) = notify
            && !self.parent_has_nocldstop(parent_tg, thread)
        {
            let info = make_sigchld_info(SIGCHLD, child_tgid, CLD_STOPPED, reported_sig);
            let _ = self.queue_group_signal(parent_tg, SIGCHLD, info, thread);
        }
        outcome
    }

    /// Record a job-control continuation on `tg` (`SIGCONT`), clearing stopped
    /// state, setting `WAIT_EVENT_CONTINUED`, waking parent's `child_wait_queue`,
    /// and queuing `SIGCHLD` to parent (unless `SA_NOCLDSTOP`).
    pub fn notify_group_continued(&self, tg: Handle<ThreadGroup>, thread: &RegisteredThread) {
        let continue_epoch =
            self.tg_signal_lock
                .write(&self.thread_groups, tg)
                .and_then(|mut tg_guard| {
                    if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                        a.stop_task.store(Handle::INVALID, Ordering::Release);
                    }
                    let st = tg_guard.write(&self.tg_sig_state);
                    let epoch = if st.stopped & GROUP_STOPPED != 0 {
                        st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
                        Some(st.stop_continue_epoch)
                    } else {
                        None
                    };
                    st.stopped = 0;
                    st.stop_signal = 0;
                    self.clear_group_stop_pending_locked(&mut tg_guard, false);
                    epoch
                });
        if let Some(epoch) = continue_epoch {
            self.report_group_continued(tg, epoch, thread);
        }
    }

    /// Tell the parent that `tg` continued for `expected_epoch`, unless another
    /// stop/continue transition has occurred since (stale report).
    ///
    /// Like Linux's `signal_struct->flags` (`SIGNAL_STOP_STOPPED` /
    /// `SIGNAL_STOP_CONTINUED` in `kernel/signal.c:do_notify_parent_cldstop` and
    /// `kernel/exit.c:wait_task_stopped`/`wait_task_continued`), `wait_event_flags`
    /// keeps only the latest pending stop/continue bit (overwriting the opposite bit
    /// on transition), while `SIGCHLD` is a standard coalesced signal. Checking
    /// `stop_continue_epoch == expected_epoch` under `process_tree_lock` +
    /// `tg_signal_lock` prevents a delayed continue report from an earlier running
    /// period from resurrecting `WAIT_EVENT_CONTINUED` or sending a duplicate
    /// `SIGCHLD` after a later stop/continue cycle has already been reported or
    /// consumed by the parent.
    pub(crate) fn report_group_continued(
        &self,
        tg: Handle<ThreadGroup>,
        expected_epoch: u64,
        thread: &RegisteredThread,
    ) {
        let notify = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
            else {
                return;
            };
            let stale = self
                .tg_signal_lock
                .read(&self.thread_groups, tg)
                .is_none_or(|g| {
                    let st = g.read(&self.tg_sig_state);
                    st.stopped & GROUP_STOPPED != 0 || st.stop_continue_epoch != expected_epoch
                });
            if stale {
                return;
            }
            let child_tgid = {
                let Some(lc) = self
                    .tg_lifecycle
                    .write_with(&mut pt_guard, &self.thread_groups, tg)
                else {
                    return;
                };
                if lc.state != PROC_STATE_ALIVE {
                    return;
                }
                lc.stop_signal = 0;
                lc.wait_event_flags =
                    (lc.wait_event_flags & !WAIT_EVENT_STOPPED) | WAIT_EVENT_CONTINUED;
                lc.tgid
            };
            self.notify_parent_wait_queue_locked(&pt_guard, links.parent, thread)
                .then_some((links.parent, child_tgid))
        };

        if let Some((parent_tg, child_tgid)) = notify
            && !self.parent_has_nocldstop(parent_tg, thread)
        {
            let info = make_sigchld_info(
                SIGCHLD,
                child_tgid,
                CLD_CONTINUED,
                rvisor_kernel_abi::signal::SIGCONT,
            );
            let _ = self.queue_group_signal(parent_tg, SIGCHLD, info, thread);
        }
    }

    /// Wake `parent`'s `child_wait_queue`; `false` when there is no parent.
    fn notify_parent_wait_queue_locked(
        &self,
        pt_guard: &impl ReadLockToken,
        parent: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> bool {
        if !parent.is_valid() {
            return false;
        }
        if let Some(p_lc) = self
            .tg_lifecycle
            .read_with(pt_guard, &self.thread_groups, parent)
            .copied()
            && p_lc.child_wait_queue.is_valid()
        {
            let mut dummy_def = DeferredList::new();
            let _ = self
                .wait_table
                .notify(p_lc.child_wait_queue, 1, thread, &mut dummy_def);
        }
        true
    }

    fn parent_has_nocldstop(
        &self,
        parent_tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> bool {
        self.sigaction(parent_tg, SIGCHLD, None, thread)
            .is_ok_and(|act| (act.flags & SA_NOCLDSTOP) != 0)
    }

    // =========================================================================
    // PID/TID Lookups, Process Groups, Subreaper, and tkill / tgkill / kill
    // =========================================================================

    /// Look up a live `Task` handle by its `tid`.
    pub fn find_task_by_tid(&self, tid: u32) -> Option<Handle<Task>> {
        let h = self.pid_index.read().unwrap().tids.get(&tid).copied()?;
        self.tasks.is_live(h).then_some(h)
    }

    /// Look up a live `ThreadGroup` handle by its `pid` (`tgid`).
    pub fn find_thread_group_by_pid(&self, pid: u32) -> Option<Handle<ThreadGroup>> {
        let h = self.pid_index.read().unwrap().tgids.get(&pid).copied()?;
        self.thread_groups.is_live(h).then_some(h)
    }

    /// Rebuild the runtime `tid`/`tgid` lookup index from live table rows
    /// (called on snapshot restore).
    pub fn rebuild_pid_index(&self, thread: &RegisteredThread) {
        let mut new_tids = std::collections::HashMap::new();
        let mut new_tgids = std::collections::HashMap::new();
        let pin = thread.pin();
        self.tasks.for_each_live(|h| {
            if let Some(m) = self.task_meta.get(&pin, &self.tasks, h) {
                new_tids.insert(m.tid, h);
            }
        });
        self.thread_groups.for_each_live(|h| {
            if let Some(m) = self.tg_meta.get(&pin, &self.thread_groups, h) {
                new_tgids.insert(m.tgid, h);
            }
        });
        let mut idx = self.pid_index.write().unwrap();
        idx.tids = new_tids;
        idx.tgids = new_tgids;
    }

    /// Linux `tgkill(tgid, tid, sig)`: send a thread-directed signal to `tid`,
    /// verifying that `tid` belongs to thread group `tgid`.
    ///
    /// - `signo == 0`: validates target existence and returns `Ok(false)`.
    /// - Returns `Err(Errno::ESRCH)` if `tid` does not exist or its `tgid != tgid`.
    pub fn tgkill(
        &self,
        tgid: u32,
        tid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let task = self.find_task_by_tid(tid).ok_or(Errno::ESRCH)?;
        let meta = self.task_meta(thread, task).ok_or(Errno::ESRCH)?;
        if meta.tgid != tgid {
            return Err(Errno::ESRCH);
        }
        if signo == 0 {
            return Ok(false);
        }
        self.queue_task_signal(task, signo, info, thread)
    }

    /// Linux `tkill(tid, sig)`: send a thread-directed signal to `tid`.
    ///
    /// - `signo == 0`: validates target existence and returns `Ok(false)`.
    pub fn tkill(
        &self,
        tid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let task = self.find_task_by_tid(tid).ok_or(Errno::ESRCH)?;
        if signo == 0 {
            return Ok(false);
        }
        self.queue_task_signal(task, signo, info, thread)
    }

    /// Send a process-directed signal to process `pid` (`kill(pid, sig)` for `pid > 0`).
    pub fn kill_process(
        &self,
        pid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let tg = self.find_thread_group_by_pid(pid).ok_or(Errno::ESRCH)?;
        if signo == 0 {
            return Ok(false);
        }
        self.queue_group_signal(tg, signo, info, thread)
    }

    /// Send a process-directed signal to every alive process in process group `pgid`.
    ///
    /// Returns the number of matching target processes, or `Err(Errno::ESRCH)`
    /// if no process belongs to `pgid`.
    pub fn kill_process_group(
        &self,
        pgid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let mut targets = Vec::new();
        {
            let pt_guard = self.process_tree_lock.read();
            self.thread_groups.for_each_live(|tg| {
                if let Some(links) = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)
                    && links.pgid == pgid
                    && self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, tg)
                        .is_some_and(|lc| lc.state == PROC_STATE_ALIVE)
                {
                    targets.push(tg);
                }
            });
        }
        if targets.is_empty() {
            return Err(Errno::ESRCH);
        }
        if signo != 0 {
            for &tg in &targets {
                let _ = self.queue_group_signal(tg, signo, info, thread);
            }
        }
        Ok(targets.len())
    }

    /// Return the parent PID (`ppid`) of `tg`, or `0` if `tg` has no parent (init).
    pub fn thread_group_ppid(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> Option<u32> {
        let parent = {
            let pt_guard = self.process_tree_lock.read();
            self.tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)?
                .parent
        };
        if !parent.is_valid() {
            return Some(0);
        }
        Some(self.thread_group_meta(thread, parent).map_or(0, |m| m.tgid))
    }

    /// Return `(pgid, sid)` of `tg` under `LockLevel::ProcessTree`.
    pub fn thread_group_pgid_sid(&self, tg: Handle<ThreadGroup>) -> Option<(u32, u32)> {
        let pt_guard = self.process_tree_lock.read();
        let links = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)?;
        Some((links.pgid, links.sid))
    }

    fn is_alive_locked(&self, guard: &impl ReadLockToken, tg: Handle<ThreadGroup>) -> bool {
        self.tg_lifecycle
            .read_with(guard, &self.thread_groups, tg)
            .is_some_and(|lc| lc.state == PROC_STATE_ALIVE)
    }

    /// Session of process group `pgid`, or `None` when it has no live member.
    pub fn process_group_session(&self, pgid: u32) -> Option<u32> {
        let pt_guard = self.process_tree_lock.read();
        let mut sid = None;
        self.thread_groups.for_each_live(|tg| {
            if sid.is_none()
                && let Some(links) = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)
                && links.pgid == pgid
                && self.is_alive_locked(&pt_guard, tg)
            {
                sid = Some(links.sid);
            }
        });
        sid
    }

    /// POSIX orphaned process group: no live member of `pgid` has a live parent in
    /// another process group of the same session.
    pub fn is_orphaned_process_group(&self, pgid: u32) -> bool {
        let pt_guard = self.process_tree_lock.read();
        self.is_orphaned_pgrp_locked(&pt_guard, pgid)
    }

    fn is_orphaned_pgrp_locked(&self, guard: &impl ReadLockToken, pgid: u32) -> bool {
        let mut orphaned = true;
        self.thread_groups.for_each_live(|tg| {
            if orphaned
                && let Some(links) = self.tg_tree.read_with(guard, &self.thread_groups, tg)
                && links.pgid == pgid
                && self.is_alive_locked(guard, tg)
                && links.parent.is_valid()
                && self.is_alive_locked(guard, links.parent)
                && let Some(parent) =
                    self.tg_tree
                        .read_with(guard, &self.thread_groups, links.parent)
                && parent.sid == links.sid
                && parent.pgid != pgid
            {
                orphaned = false;
            }
        });
        orphaned
    }

    /// Returns `true` if any live process in `pgid` is currently in a job-control stop.
    ///
    /// Lock order: called under `LockLevel::ProcessTree` (70), briefly acquires
    /// `LockLevel::ThreadGroupSignal` (80) one thread group at a time.
    fn pgrp_has_stopped_member_locked(&self, guard: &impl ReadLockToken, pgid: u32) -> bool {
        let mut has_stopped = false;
        self.thread_groups.for_each_live(|tg| {
            if !has_stopped
                && let Some(links) = self.tg_tree.read_with(guard, &self.thread_groups, tg)
                && links.pgid == pgid
                && self.is_alive_locked(guard, tg)
                && self
                    .tg_signal_lock
                    .read(&self.thread_groups, tg)
                    .is_some_and(|g| g.read(&self.tg_sig_state).stopped & GROUP_STOPPED != 0)
            {
                has_stopped = true;
            }
        });
        has_stopped
    }

    /// Deliver `SIGHUP` followed by `SIGCONT` to every live process in a newly
    /// orphaned process group containing stopped members (POSIX / Linux
    /// `kill_orphaned_pgrp`). Must be called with zero kernel locks held.
    fn kill_orphaned_pgrp(&self, pgid: u32, thread: &RegisteredThread) {
        let info = SigInfo {
            code: SI_KERNEL,
            ..SigInfo::default()
        };
        let _ = self.kill_process_group(pgid, SIGHUP, info, thread);
        let _ = self.kill_process_group(pgid, SIGCONT, info, thread);
    }

    /// Collect the distinct valid [`FsContext`] handles of all live tasks belonging
    /// to session `sid` (used by `session_clear_tty`).
    pub fn session_fs_contexts(
        &self,
        sid: u32,
        thread: &RegisteredThread,
    ) -> Vec<Handle<FsContext>> {
        if sid == 0 {
            return Vec::new();
        }
        let tgs: Vec<Handle<ThreadGroup>> = {
            let pt_guard = self.process_tree_lock.read();
            let mut out = Vec::new();
            self.thread_groups.for_each_live(|tg| {
                if let Some(links) = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)
                    && links.sid == sid
                    && self.is_alive_locked(&pt_guard, tg)
                {
                    out.push(tg);
                }
            });
            out
        };
        let mut contexts = Vec::new();
        for tg in tgs {
            if let Some(tasks) = self.thread_group_tasks(tg) {
                for task in tasks {
                    if let Some(h) = self.task_handles(thread, task)
                        && h.fs_context.is_valid()
                        && !contexts.contains(&h.fs_context)
                    {
                        contexts.push(h.fs_context);
                    }
                }
            }
        }
        contexts
    }

    /// Update `tg`'s process group ID (`setpgid`). Pass `pgid == 0` to set
    /// `pgid = tg.tgid`.
    pub fn set_pgid(&self, tg: Handle<ThreadGroup>, pgid: u32) -> Result<u32, Errno> {
        let mut pt_guard = self.process_tree_lock.write();
        let tgid = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?
            .tgid;
        let new_pgid = if pgid == 0 { tgid } else { pgid };
        let links = self
            .tg_tree
            .write_with(&mut pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        links.pgid = new_pgid;
        Ok(new_pgid)
    }

    /// Like [`Self::set_pgid`], and also checks whether moving `tg` newly orphaned
    /// either its old or new process group while it had stopped members (POSIX /
    /// Linux `kill_orphaned_pgrp`), sending `SIGHUP` + `SIGCONT` if so.
    ///
    /// Returns `(new_pgid, orphaned_pgrp_signaled)`.
    pub fn set_pgid_with_orphan_check(
        &self,
        tg: Handle<ThreadGroup>,
        pgid: u32,
        thread: &RegisteredThread,
    ) -> Result<(u32, bool), Errno> {
        let (new_pgid, orphaned_to_kill) = {
            let mut pt_guard = self.process_tree_lock.write();
            let tgid = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?
                .tgid;
            let new_pgid = if pgid == 0 { tgid } else { pgid };
            let old_pgid = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?
                .pgid;

            let mut candidates: Vec<u32> = Vec::new();
            if old_pgid != new_pgid {
                for &cand in &[old_pgid, new_pgid] {
                    if cand != 0
                        && !candidates.contains(&cand)
                        && !self.is_orphaned_pgrp_locked(&pt_guard, cand)
                    {
                        candidates.push(cand);
                    }
                }
            }

            let links = self
                .tg_tree
                .write_with(&mut pt_guard, &self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?;
            links.pgid = new_pgid;

            let mut to_kill = Vec::new();
            for cand in candidates {
                if self.is_orphaned_pgrp_locked(&pt_guard, cand)
                    && self.pgrp_has_stopped_member_locked(&pt_guard, cand)
                {
                    to_kill.push(cand);
                }
            }
            (new_pgid, to_kill)
        };

        let signaled = !orphaned_to_kill.is_empty();
        for cand in orphaned_to_kill {
            self.kill_orphaned_pgrp(cand, thread);
        }
        Ok((new_pgid, signaled))
    }

    /// Create a new session (`setsid`): sets both `sid` and `pgid` to `tg.tgid`.
    ///
    /// Returns `Err(Errno::EPERM)` if any process group (not only `tg`'s own)
    /// already has `pgid == tg.tgid`, as Linux does.
    pub fn set_sid(&self, tg: Handle<ThreadGroup>) -> Result<u32, Errno> {
        let mut pt_guard = self.process_tree_lock.write();
        let tgid = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?
            .tgid;
        let mut group_exists = false;
        self.thread_groups.for_each_live(|other| {
            group_exists |= self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, other)
                .is_some_and(|l| l.pgid == tgid);
        });
        if group_exists {
            return Err(Errno::EPERM);
        }
        let links = self
            .tg_tree
            .write_with(&mut pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        links.pgid = tgid;
        links.sid = tgid;
        Ok(tgid)
    }

    /// Enable or disable `PR_SET_CHILD_SUBREAPER` on `tg`.
    pub fn set_child_subreaper(&self, tg: Handle<ThreadGroup>, enabled: bool) -> Result<(), Errno> {
        let mut pt_guard = self.process_tree_lock.write();
        let lc = self
            .tg_lifecycle
            .write_with(&mut pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        lc.is_child_subreaper = u32::from(enabled);
        Ok(())
    }

    /// Query `PR_GET_CHILD_SUBREAPER` on `tg`.
    pub fn is_child_subreaper(&self, tg: Handle<ThreadGroup>) -> Option<bool> {
        let pt_guard = self.process_tree_lock.read();
        let lc = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)?;
        Some(lc.is_child_subreaper != 0)
    }

    /// Returns `true` if `tg` has transitioned to `PROC_STATE_ZOMBIE`.
    pub fn thread_group_is_zombie(&self, tg: Handle<ThreadGroup>) -> Option<bool> {
        let pt_guard = self.process_tree_lock.read();
        let lc = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)?;
        Some(lc.state == PROC_STATE_ZOMBIE)
    }

    /// Return the encoded Linux `wstatus` stored on `tg`.
    pub fn thread_group_wait_status(&self, tg: Handle<ThreadGroup>) -> Option<i32> {
        let pt_guard = self.process_tree_lock.read();
        let lc = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)?;
        Some(lc.wait_status)
    }

    /// Snapshot the list of child `ThreadGroup` handles of `tg`.
    pub fn thread_group_children(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<Vec<Handle<ThreadGroup>>> {
        let pt_guard = self.process_tree_lock.read();
        let links = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)?;
        let mut out = Vec::with_capacity(links.children.len() as usize);
        let mut cur = links.children.head;
        while cur.is_valid() {
            out.push(cur);
            cur = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, cur)
                .map_or(Handle::INVALID, |l| l.sibling_links.next);
        }
        Some(out)
    }

    /// Snapshot the list of live `Task` handles currently belonging to `tg`.
    pub fn thread_group_tasks(&self, tg: Handle<ThreadGroup>) -> Option<Vec<Handle<Task>>> {
        let tg_guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        let head = *tg_guard.read(&self.tg_tasks);
        let mut out = Vec::with_capacity(head.len() as usize);
        let mut cur = head.head;
        while cur.is_valid() {
            out.push(cur);
            cur = self
                .task_tg_links
                .try_read(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
        }
        Some(out)
    }

    /// Return the sandbox's `init` (`pid 1`) `ThreadGroup` handle (`Handle::INVALID`
    /// if not yet spawned).
    #[inline]
    pub fn init_thread_group(&self) -> Handle<ThreadGroup> {
        self.init_tg.load(Ordering::Acquire)
    }

    // --- Per-task TLS / clear_child_tid / set_child_tid / robust_list helpers ---

    /// Read a task's `clear_child_tid` pointer.
    #[inline]
    pub fn clear_child_tid(&self, owner: &PrivateOwner<Task>) -> u64 {
        self.private_state(owner).clear_child_tid
    }

    /// Update a task's `clear_child_tid` pointer (`set_tid_address(2)`).
    #[inline]
    pub fn set_clear_child_tid(&self, owner: &mut PrivateOwner<Task>, uaddr: u64) {
        self.private_state_mut(owner).clear_child_tid = uaddr;
    }

    /// Read a task's `set_child_tid` pointer.
    #[inline]
    pub fn set_child_tid(&self, owner: &PrivateOwner<Task>) -> u64 {
        self.private_state(owner).set_child_tid
    }

    /// Read a task's TLS pointer (`tpidr_el0`).
    #[inline]
    pub fn tls(&self, owner: &PrivateOwner<Task>) -> u64 {
        self.general_regs(owner).tpidr_el0
    }

    /// Update a task's TLS pointer (`tpidr_el0`).
    #[inline]
    pub fn set_tls(&self, owner: &mut PrivateOwner<Task>, tls: u64) {
        self.general_regs_mut(owner).tpidr_el0 = tls;
    }

    /// Register a task's robust futex list (`set_robust_list(2)`), validating
    /// `len == ROBUST_LIST_HEAD_SIZE` (24 bytes on 64-bit Linux).
    #[inline]
    pub fn set_robust_list(
        &self,
        owner: &mut PrivateOwner<Task>,
        head: u64,
        len: u64,
    ) -> Result<(), Errno> {
        if len != crate::futex::ROBUST_LIST_HEAD_SIZE {
            return Err(Errno::EINVAL);
        }
        let task = owner.handle();
        let st = self.private_state_mut(owner);
        st.robust_list_head = head;
        st.robust_list_len = len;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.robust_list_head.store(head, Ordering::Release);
            a.robust_list_len.store(len, Ordering::Release);
        }
        Ok(())
    }

    /// Clear a task's robust futex list (e.g. on `execve`).
    #[inline]
    pub fn clear_robust_list(&self, owner: &mut PrivateOwner<Task>) {
        let task = owner.handle();
        let st = self.private_state_mut(owner);
        st.robust_list_head = 0;
        st.robust_list_len = 0;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.robust_list_head.store(0, Ordering::Release);
            a.robust_list_len.store(0, Ordering::Release);
        }
    }

    /// Read a task's registered `(robust_list_head, robust_list_len)` (`get_robust_list(2)`).
    #[inline]
    pub fn get_robust_list(&self, owner: &PrivateOwner<Task>) -> (u64, u64) {
        let st = self.private_state(owner);
        (st.robust_list_head, st.robust_list_len)
    }

    /// Read any live task's registered `(robust_list_head, robust_list_len)` lock-free.
    #[inline]
    pub fn get_robust_list_for_task(&self, task: Handle<Task>) -> Option<(u64, u64)> {
        let a = self.task_atomics.get_guarded(&self.tasks, task)?;
        let len = a.robust_list_len.load(Ordering::Acquire);
        let head = a.robust_list_head.load(Ordering::Acquire);
        Some((head, len))
    }

    // =========================================================================
    // Ptrace State Management (`ptrace(2)`)
    // =========================================================================

    /// Return the ptrace attachment state of `tg`, if traced.
    #[inline]
    pub fn ptrace_state(&self, tg: Handle<ThreadGroup>) -> Option<PtraceState> {
        self.ptrace.read().unwrap().get(&tg).copied()
    }

    /// Return the tracing thread group of `tg`, or `Handle::INVALID` if untraced.
    #[inline]
    pub fn ptrace_tracer(&self, tg: Handle<ThreadGroup>) -> Handle<ThreadGroup> {
        self.ptrace_state(tg)
            .map_or(Handle::INVALID, |st| st.tracer)
    }

    /// Whether `tg` is currently traced via `ptrace(2)`.
    #[inline]
    pub fn is_traced(&self, tg: Handle<ThreadGroup>) -> bool {
        self.ptrace_tracer(tg).is_valid()
    }

    /// `ptrace(PTRACE_TRACEME)`: mark caller `tg` as traced by its parent.
    pub fn ptrace_traceme(&self, tg: Handle<ThreadGroup>) -> Result<(), Errno> {
        let pt_guard = self.process_tree_lock.read();
        let parent = self
            .tg_tree
            .read_with(&pt_guard, &self.thread_groups, tg)
            .map_or(Handle::INVALID, |l| l.parent);
        if !parent.is_valid() || !self.is_alive_locked(&pt_guard, parent) {
            return Err(Errno::EPERM);
        }
        let mut pmap = self.ptrace.write().unwrap();
        if pmap.contains_key(&tg) {
            return Err(Errno::EPERM);
        }
        pmap.insert(
            tg,
            PtraceState {
                tracer: parent,
                options: 0,
                stop_event: 0,
            },
        );
        Ok(())
    }

    /// `ptrace(PTRACE_ATTACH | PTRACE_SEIZE)`: attach `tracer` to `target`.
    pub fn ptrace_attach(
        &self,
        tracer: Handle<ThreadGroup>,
        target: Handle<ThreadGroup>,
        send_sigstop: bool,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        if tracer == target {
            return Err(Errno::EPERM);
        }
        {
            let pt_guard = self.process_tree_lock.read();
            if !self.is_alive_locked(&pt_guard, target) {
                return Err(Errno::ESRCH);
            }
            let mut pmap = self.ptrace.write().unwrap();
            if pmap.contains_key(&target) {
                return Err(Errno::EPERM);
            }
            pmap.insert(
                target,
                PtraceState {
                    tracer,
                    options: 0,
                    stop_event: 0,
                },
            );
        }
        if send_sigstop {
            let _ = self.queue_group_signal(target, SIGSTOP, SigInfo::default(), thread);
        }
        Ok(())
    }

    /// `ptrace(PTRACE_SETOPTIONS)`: configure `PTRACE_O_*` options on a stopped tracee.
    pub fn ptrace_setoptions(
        &self,
        tracer: Handle<ThreadGroup>,
        target: Handle<ThreadGroup>,
        options: u32,
    ) -> Result<(), Errno> {
        if (options & !PTRACE_O_MASK) != 0 {
            return Err(Errno::EINVAL);
        }
        if !self.is_group_stopped(target) {
            return Err(Errno::ESRCH);
        }
        let mut pmap = self.ptrace.write().unwrap();
        let Some(st) = pmap.get_mut(&target) else {
            return Err(Errno::ESRCH);
        };
        if st.tracer != tracer {
            return Err(Errno::ESRCH);
        }
        st.options = options;
        Ok(())
    }

    /// `ptrace(PTRACE_CONT | PTRACE_DETACH)`: resume a stopped tracee, optionally
    /// substituting `sig` on the trapped thread (or detaching when `detach == true`).
    pub fn ptrace_cont(
        &self,
        tracer: Handle<ThreadGroup>,
        target: Handle<ThreadGroup>,
        sig: i32,
        detach: bool,
        _thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        if sig != 0 && !is_valid_signal(sig) {
            return Err(Errno::EIO);
        }
        if !self.is_group_stopped(target) {
            return Err(Errno::ESRCH);
        }
        {
            let mut pmap = self.ptrace.write().unwrap();
            let Some(st) = pmap.get_mut(&target) else {
                return Err(Errno::ESRCH);
            };
            if st.tracer != tracer {
                return Err(Errno::ESRCH);
            }
            if detach {
                pmap.remove(&target);
            } else {
                st.stop_event = 0;
            }
        }
        let tasks_to_wake = self.ptrace_clear_group_stop(target, sig);
        for t in tasks_to_wake {
            self.waiters.wake_event(t);
        }
        Ok(())
    }

    /// Clear a ptrace-stopped group's stop state, per-task stop-participation
    /// marks, and synthetic sibling `SIGSTOP`s without waking the threads yet.
    /// When `substitute_sig != 0`, records it on the trapped task under
    /// `tg_signal_lock` before clearing `GROUP_STOPPED` so the tracee substitutes
    /// it on exit from the stop.
    fn ptrace_clear_group_stop(
        &self,
        tg: Handle<ThreadGroup>,
        substitute_sig: i32,
    ) -> Vec<Handle<Task>> {
        let mut pt_guard = self.process_tree_lock.write();
        if let Some(lc) = self
            .tg_lifecycle
            .write_with(&mut pt_guard, &self.thread_groups, tg)
        {
            lc.stop_signal = 0;
            lc.wait_event_flags &= !WAIT_EVENT_STOPPED;
        }
        if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
            let stop_task = self
                .tg_atomics
                .get_guarded(&self.thread_groups, tg)
                .map_or(Handle::INVALID, |a| {
                    a.stop_task.swap(Handle::INVALID, Ordering::AcqRel)
                });
            if substitute_sig != 0 {
                let target_task = if stop_task.is_valid()
                    && self.task_tg_owner.owner_of(&self.tasks, stop_task) == Some(tg)
                {
                    stop_task
                } else {
                    tg_guard.read(&self.tg_tasks).head
                };
                if target_task.is_valid()
                    && let Some(a) = self.task_atomics.get_guarded(&self.tasks, target_task)
                {
                    a.ptrace_resume_sig.store(substitute_sig, Ordering::Release);
                }
            }
            let st = tg_guard.write(&self.tg_sig_state);
            if st.stopped & GROUP_STOPPED != 0 {
                st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
            }
            st.stopped = 0;
            st.stop_signal = 0;
            self.clear_group_stop_pending_locked(&mut tg_guard, true);
            let mut v = Vec::new();
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                v.push(cur);
                cur = self
                    .task_tg_links
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
            v
        } else {
            Vec::new()
        }
    }

    /// Resume a ptrace-stopped group without emitting a `WCONTINUED` event.
    pub(crate) fn ptrace_resume_group(&self, tg: Handle<ThreadGroup>) {
        let tasks_to_wake = self.ptrace_clear_group_stop(tg, 0);
        for t in tasks_to_wake {
            self.waiters.wake_event(t);
        }
    }

    /// Record a post-`execve` ptrace stop on `tg` if traced. Returns `Some(SIGTRAP)`
    /// when the caller must park in a ptrace stop (setting `PTRACE_EVENT_EXEC` when
    /// `PTRACE_O_TRACEEXEC` is enabled).
    pub fn ptrace_prepare_exec_stop(&self, tg: Handle<ThreadGroup>) -> Option<i32> {
        let mut pmap = self.ptrace.write().unwrap();
        let st = pmap.get_mut(&tg)?;
        st.stop_event = if (st.options & PTRACE_O_TRACEEXEC) != 0 {
            PTRACE_EVENT_EXEC
        } else {
            0
        };
        Some(SIGTRAP)
    }
}
