#![forbid(unsafe_code)]

//! Tasks, signal queues, clocks, process tree, futexes, wait table, narrow wait
//! interface, and stop-the-world coordinator (`rvisor-kernel-task`, Packages R4,
//! R6 task half, F7, F10 task half, S3, S5a/S5b helpers).
//!
//! # Architecture
//! - **Columnar tables ([`TaskTables`]):** `Table<Task>`, `Table<ThreadGroup>`,
//!   and `Table<SignalHandlers>` over `rvisor-kernel-table`, storing handles to
//!   higher kernel object kinds strictly via `rvisor_kernel_core::kind::*`
//!   markers (zero upward crate dependencies).
//! - **Task private ownership:** `OwnershipColumn<Task>` (`Unbound`/`Running`/
//!   `Parked`/`Claimed`) protects [`TaskGeneralRegs`], separate [`TaskFpState`]
//!   (Issue #20), fixed-layout zero-padding [`RestartRecord`], and
//!   [`TaskPrivateState`]. Offline quiescence transitions never surrender
//!   private-row ownership.
//! - **Multi-thread groups & process tree ([`process`]):** `clone_thread` /
//!   `clone_thread_with_options` (`CLONE_THREAD`), `fork_process`, zombie
//!   lifecycle, `wait4`/`waitpid` (`wait_for_child`), reparenting to init or
//!   subreaper (`PR_SET_CHILD_SUBREAPER`), `tkill`/`tgkill`, and `SIGCHLD`.
//! - **Sharded futex table & robust list ([`futex`]):** power-of-two cache-line-
//!   padded hash buckets at `LockLevel::FutexBucket` with ascending bucket-index
//!   locking on `futex_requeue` / `futex_cmp_requeue`, non-faulting
//!   [`GuestFutexMemory`] seam dropping locks before `WouldFault`, and
//!   `exit_robust_list` (`FUTEX_OWNER_DIED` + waiter wake).
//! - **Stop-the-world coordinator ([`stw`]):** serialized [`StopTheWorldCoordinator`]
//!   with `WorldStoppedGuard`, vCPU kick hook, interruptible wait unwind, and
//!   short-wait timeout rollback (never aborting `WaitKind::Short`).
//! - **Clocks, sleep, & S5a rebase ([`clock`]):** `CLOCK_MONOTONIC`,
//!   `CLOCK_REALTIME`, and friends read strictly through
//!   `rvisor_kernel_core::host()` (Rule H1), with [`ClockRebase`] /
//!   [`ClockOffsets`] and absolute deadlines persisted in [`RestartRecord`].
//! - **Intrusive wait table ([`wait_queue`]):** Container-guarded
//!   `WaitQueue`/`WaitEntry` tables at `LockLevel::WaitQueue` with a closed set
//!   of [`WakeKind`]s (`Task` woken inline; `Epoll`/`Async` deferred onto a
//!   table-backed [`DeferredList`](rvisor_kernel_table::DeferredList) drained
//!   only with zero kernel locks held) and a clone `sandbox_epoch` (S5b).
//! - **Narrow two-kind wait interface ([`wait`]):** [`WaitKind::Interruptible`]
//!   (wakes on stop-the-world or unblocked signal) vs [`WaitKind::Short`]
//!   (ignores stop-the-world so mid-commit pager waits are never aborted).
//! - **Signal queues, masks, and handler sets ([`signal`]):** Standard signal
//!   coalescing (`1..=31`), FIFO RT signal queuing (`32..=64`) with `SigInfo`,
//!   unblockable/unignorable `SIGKILL`/`SIGSTOP`, and `CLONE_SIGHAND` shareable
//!   `SignalHandlers` locked at `LockLevel::ThreadGroupSignal` ->
//!   `LockLevel::SignalHandlers` with `execve` copy/reset isolation.

pub mod caps;
pub mod clock;
pub mod cputime;
pub mod creds;
pub mod futex;
pub mod itimer;
pub mod process;
pub mod regs;
pub mod resources;
pub mod restart;
pub mod signal;
pub mod snapshot;
pub mod stw;
pub mod tables;
pub mod wait;
pub mod wait_queue;

pub use caps::{
    CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FOWNER, CAP_FSETID, CAP_FULL_SET, CAP_LAST_CAP,
    CAP_SYS_ADMIN, CAP_SYS_NICE, CapSets, TaskCaps,
};
pub use clock::{
    ClockId, ClockOffsets, ClockRebase, Deadline, SnapshotClocks, VvarClockSource,
    apply_signed_offset, timespec_to_nanos,
};
pub use cputime::{CpuTimes, GroupCpuTime, TaskCpuTime, set_user_time_accounting};
pub use creds::{NGROUPS_MAX, TaskCredentials, TaskCredsRow};
pub use futex::{
    DEFAULT_FUTEX_BUCKETS, FUTEX_BITSET_MATCH_ANY, FUTEX_CLOCK_REALTIME, FUTEX_CMD_MASK,
    FUTEX_CMP_REQUEUE, FUTEX_LOCK_PI, FUTEX_OP_ADD, FUTEX_OP_ANDN, FUTEX_OP_CMP_EQ,
    FUTEX_OP_CMP_GE, FUTEX_OP_CMP_GT, FUTEX_OP_CMP_LE, FUTEX_OP_CMP_LT, FUTEX_OP_CMP_NE,
    FUTEX_OP_OPARG_SHIFT, FUTEX_OP_OR, FUTEX_OP_SET, FUTEX_OP_XOR, FUTEX_OWNER_DIED,
    FUTEX_PRIVATE_FLAG, FUTEX_REQUEUE, FUTEX_TID_MASK, FUTEX_TRYLOCK_PI, FUTEX_UNLOCK_PI,
    FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAITERS, FUTEX_WAKE, FUTEX_WAKE_BITSET, FUTEX_WAKE_OP,
    FutexBucketKind, FutexError, FutexKey, FutexMemError, FutexRequeueResult, FutexTable,
    FutexWaiterKind, GuestFutexMemory, PiLockBegin, ROBUST_LIST_HEAD_SIZE, ROBUST_LIST_LIMIT,
    RobustListExitReport, RobustListState, futex_wake_op_val3,
};
pub use itimer::{GroupItimers, ITIMER_PROF, ITIMER_REAL, ITIMER_VIRTUAL, ItimerValue};
pub use process::{
    CLD_CONTINUED, CLD_DUMPED, CLD_EXITED, CLD_KILLED, CLD_STOPPED, ExitStatus, ExitTaskResult,
    ForkOptions, GroupStop, PROC_STATE_ALIVE, PROC_STATE_REAPED, PROC_STATE_ZOMBIE,
    PTRACE_EVENT_EXEC, PTRACE_O_EXITKILL, PTRACE_O_MASK, PTRACE_O_SUSPEND_SECCOMP,
    PTRACE_O_TRACECLONE, PTRACE_O_TRACEEXEC, PTRACE_O_TRACEEXIT, PTRACE_O_TRACEFORK,
    PTRACE_O_TRACESECCOMP, PTRACE_O_TRACESYSGOOD, PTRACE_O_TRACEVFORK, PTRACE_O_TRACEVFORKDONE,
    ProcessLifecycleState, PtraceState, ThreadCloneOptions, WAIT_EVENT_CONTINUED,
    WAIT_EVENT_STOPPED, WALL, WCLONE, WCONTINUED, WEXITED, WNOHANG, WNOTHREAD, WNOWAIT,
    WSKIP_EXITED, WSTATUS_CONTINUED, WSTOPPED, WUNTRACED, WaitChildError, WaitChildResult,
    group_exit_signaled, group_exit_wstatus, make_sigchld_info, wcoredump, wexitstatus,
    wifcontinued, wifexited, wifsignaled, wifstopped, wstatus_exited, wstatus_signaled,
    wstatus_stopped, wstopsig, wtermsig,
};
pub use regs::{
    FpExtState, MAX_FP_EXT_TAIL_BYTES, MIN_FP_EXT_TAIL_BYTES, TaskFpState, TaskGeneralRegs,
    combine_regs, split_regs,
};
pub use resources::{
    GroupResources, NR_OPEN_HARD_MAX, NR_OPEN_MAX, RLIM_INFINITY, RLIM_NLIMITS, RLIMIT_AS,
    RLIMIT_CORE, RLIMIT_CPU, RLIMIT_DATA, RLIMIT_FSIZE, RLIMIT_LOCKS, RLIMIT_MEMLOCK,
    RLIMIT_MSGQUEUE, RLIMIT_NICE, RLIMIT_NOFILE, RLIMIT_NPROC, RLIMIT_RSS, RLIMIT_RTPRIO,
    RLIMIT_RTTIME, RLIMIT_SIGPENDING, RLIMIT_STACK, RLimit, SUID_DUMP_USER, TASK_COMM_LEN,
    TaskIdentity,
};
pub use restart::{
    RESTART_FLAG_ACTIVE, RESTART_FLAG_BYPASS_SECCOMP, RESTART_FLAG_DEADLINE_ARMED,
    RESTART_FLAG_SAVED_SIGMASK, RestartKind, RestartRecord,
};
pub use signal::{
    DEFAULT_MAX_RT_PENDING, DefaultSignalAction, DeliveredSignal, MINSIGSTKSZ_ARM64,
    PendingSignalQueue, PlainSigAction, QueuedSigInfo, SignalActionTable, SignalDisposition,
    SignalQueueItem, default_signal_action, is_disposition_ignored, is_job_control_signal,
    is_rt_signal, is_std_signal, is_uncatchable, is_valid_signal,
};
pub use snapshot::{
    MAX_SNAPSHOT_ACTIONS_PER_TABLE, MAX_SNAPSHOT_CHILDREN_PER_GROUP, MAX_SNAPSHOT_GROUPS_PER_TASK,
    MAX_SNAPSHOT_MEMBERS_PER_GROUP, MAX_SNAPSHOT_PENDING_PER_QUEUE, MAX_SNAPSHOT_SIGNAL_HANDLERS,
    MAX_SNAPSHOT_TASKS, MAX_SNAPSHOT_THREAD_GROUPS, ProcessSnapshotState, RestoredTaskTree,
    SignalHandlersSnapshot, TASK_TREE_SNAPSHOT_MAGIC, TaskResourceIds, TaskSnapshot,
    TaskTreeSnapshot, TaskTreeSnapshotError, ThreadGroupLifecycleSnapshot, ThreadGroupSnapshot,
};
pub use stw::{StopTheWorldCoordinator, StopWorldError, WorldStoppedGuard};
pub use tables::{
    EpollWakeDrainer, GROUP_STOP_COUNT_SHIFT, GROUP_STOP_DEQUEUED, GROUP_STOPPED, GroupSignalState,
    ProcessTreeLinks, SignalFdNotifier, SpawnedTask, TASK_FLAG_ALIVE, TASK_FLAG_EXITING,
    TASK_FLAG_STOP_REQUESTED, TaskAtomics, TaskHandleSet, TaskHandles, TaskMeta, TaskPrivateState,
    TaskTables, ThreadGroupAtomics, ThreadGroupMeta,
};
pub use wait::{SleepResult, TaskWaiterTable, WaitKind, WaitResult, WaitTicket};
pub use wait_queue::{
    DeferredAction, DeferredItem, NotifyResult, WAIT_FLAG_EXCLUSIVE, WAIT_FLAG_ONE_SHOT,
    WaitEntrySpec, WaitQueueState, WaitTable, WakeKind,
};
