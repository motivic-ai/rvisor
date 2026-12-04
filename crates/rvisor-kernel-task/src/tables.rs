//! Columnar `Task`, `ThreadGroup`, and `SignalHandlers` tables, task private
//! ownership protocol, narrow wait integration, and R6 signal queues/handlers.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::Duration;

use rvisor_kernel_abi::epoll::{EPOLLHUP, EPOLLIN, EPOLLRDNORM};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESETHAND, SIG_BLOCK, SIG_DFL, SIG_IGN, SIG_SETMASK, SIG_UNBLOCK, SIGCHLD,
    SIGCONT, SIGKILL, SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, SS_DISABLE, SS_ONSTACK, SigInfo, SigSet,
    SignalStack,
};
use rvisor_kernel_arch::arm64::{FpState, GeneralRegs, Regs};
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, FdTable, FsContext, Namespace, SignalHandlers, Task, ThreadGroup,
    WaitQueue,
};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, CachePadded, ClaimedPrivateGuard, ContainerGuardedColumn,
    DeferredList, DeferredPool, DraftSlot, FrozenColumn, GlobalLock, GuardedColumn, Handle,
    ListHead, ListLinks, LockColumn, OwnerColumn, OwnershipColumn, OwnershipState, ParkedOwner,
    Plain, PrivateColumn, PrivateOwner, QuiescenceDomain, RegisteredThread, RowWriteGuard, Table,
    TableConfig, TableSet, define_atomic_row, define_plain, held_lock_count,
};

use crate::caps::{CapSets, TaskCaps};
use crate::clock::{ClockId, ClockOffsets, ClockRebase, Deadline, SnapshotClocks};
use crate::cputime::{GroupCpuTime, TaskCpuTime};
use crate::creds::{TaskCredentials, TaskCredsRow};
use crate::futex::FutexTable;
use crate::itimer::GroupItimers;
use crate::process::{ExitStatus, PROC_STATE_ALIVE, ProcessLifecycleState};
use crate::regs::{FpExtState, TaskFpState, TaskGeneralRegs, combine_regs, split_regs};
use crate::resources::{GroupResources, TaskIdentity};
use crate::restart::{RESTART_FLAG_ACTIVE, RestartKind, RestartRecord};
use crate::signal::{
    DEFAULT_MAX_RT_PENDING, DefaultSignalAction, DeliveredSignal, MINSIGSTKSZ_ARM64,
    PendingSignalQueue, QueuedSigInfo, SignalActionTable, SignalDisposition, SignalQueueItem,
    default_signal_action, is_default_siginfo, is_disposition_ignored, is_job_control_signal,
    is_rt_signal, is_std_signal, is_uncatchable, is_valid_signal,
};
use crate::wait::{SleepResult, TaskWaiterTable, WaitKind, WaitResult, WaitTicket};
use crate::wait_queue::{DeferredAction, DeferredItem, NotifyResult, WaitTable, WakeKind};

/// Task atomic state flags (stored in `TaskAtomics::state_flags`).
pub const TASK_FLAG_ALIVE: u32 = 1 << 0;
pub const TASK_FLAG_EXITING: u32 = 1 << 1;
pub const TASK_FLAG_STOP_REQUESTED: u32 = 1 << 2;

define_plain! {
    /// Immutable task identity published once at task creation (16 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct TaskMeta {
        pub thread_group: Handle<ThreadGroup>,
        pub tid: u32,
        pub tgid: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<TaskMeta>() == 16);
};

define_atomic_row! {
    /// Typed handles from a `Task` row to higher-tier kernel objects (40 bytes).
    ///
    /// Uses `rvisor_kernel_core::kind::*` markers so `rvisor-kernel-task` has
    /// zero upward crate dependencies.
    #[derive(Debug)]
    pub struct TaskHandles {
        pub address_space: AtomicHandle<AddressSpace>,
        pub fd_table: AtomicHandle<FdTable>,
        pub fs_context: AtomicHandle<FsContext>,
        pub credentials: AtomicHandle<Credentials>,
        pub namespace: AtomicHandle<Namespace>,
    }
}

/// Snapshot of a task's initial or current handles to higher kernel objects.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskHandleSet {
    pub address_space: Handle<AddressSpace>,
    pub fd_table: Handle<FdTable>,
    pub fs_context: Handle<FsContext>,
    pub credentials: Handle<Credentials>,
    pub namespace: Handle<Namespace>,
}

define_atomic_row! {
    /// Hot per-task atomic state (stored cache-line-padded via `CachePadded`
    /// per Spike 1 to eliminate false sharing across neighbouring tasks).
    #[derive(Debug)]
    pub struct TaskAtomics {
        /// Fast summary bitset of pending task-directed standard + RT signals.
        pub pending_summary: AtomicU64,
        /// Lock-free mirror of the task's blocked `SigSet` (uncatchables always 0).
        pub blocked_mask: AtomicU64,
        /// `blocked_mask` plus what an `rt_sigtimedwait` caller waits for and has unblocked:
        /// the signals a sender must not drop as ignored (for a signal blocked before the
        /// wait, Linux `blocked | real_blocked`). One word, so one load answers; two could
        /// straddle the gap between two waits.
        pub held_mask: AtomicU64,
        /// `TASK_FLAG_*` bitmask.
        pub state_flags: AtomicU32,
        /// Recorded task exit code.
        pub exit_code: AtomicI32,
        /// Lock-free mirror of `TaskPrivateState::robust_list_head` (`get_robust_list(2)`).
        pub robust_list_head: AtomicU64,
        /// Lock-free mirror of `TaskPrivateState::robust_list_len` (`get_robust_list(2)`).
        pub robust_list_len: AtomicU64,
        /// Pending signal substituted by a tracer on `PTRACE_CONT` / `PTRACE_DETACH`
        /// (`0` when none). Written under `tg_signal_lock` before clearing
        /// `GROUP_STOPPED` and consumed by the trapped task on exit from the stop.
        pub ptrace_resume_sig: AtomicI32,
    }
}

define_plain! {
    /// Private per-task kernel state protected by `OwnershipColumn<Task>`
    /// (96 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct TaskPrivateState {
        /// Guest address written/futex-woken on task exit (`set_tid_address` / `CLONE_CHILD_CLEARTID`).
        pub clear_child_tid: u64,
        /// Guest address populated with child TID on clone (`CLONE_CHILD_SETTID`).
        pub set_child_tid: u64,
        /// Robust futex list head (`set_robust_list`).
        pub robust_list_head: u64,
        /// Robust futex list length.
        pub robust_list_len: u64,
        /// Alternate signal stack base (`sigaltstack`).
        pub sigaltstack_sp: u64,
        /// Alternate signal stack length (`sigaltstack`).
        pub sigaltstack_size: u64,
        /// Authoritative blocked signal bitmask (uncatchables always stripped).
        pub blocked_mask: u64,
        /// Temporarily displaced signal mask (`rt_sigsuspend` / `ppoll`).
        pub saved_sigmask: u64,
        /// Table-backed per-task deferred work list (preserved across snapshots).
        pub deferred: DeferredList,
        /// Alternate signal stack flags (`SS_DISABLE` / `SS_ONSTACK`).
        pub sigaltstack_flags: u32,
        /// Non-zero if `saved_sigmask` is currently active.
        pub has_saved_sigmask: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<TaskPrivateState>() == 96);
};

impl TaskPrivateState {
    #[inline]
    pub fn initial() -> Self {
        Self {
            sigaltstack_flags: SS_DISABLE,
            ..Self::zeroed()
        }
    }

    #[inline]
    pub const fn blocked_sigset(&self) -> SigSet {
        SigSet(self.blocked_mask).without_uncatchable()
    }

    #[inline]
    pub const fn signal_stack(&self) -> SignalStack {
        SignalStack {
            sp: self.sigaltstack_sp,
            flags: self.sigaltstack_flags,
            _pad: 0,
            size: self.sigaltstack_size,
        }
    }
}

define_plain! {
    /// Immutable thread-group identity published once at creation (16 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct ThreadGroupMeta {
        pub leader: Handle<Task>,
        pub tgid: u32,
        pub _pad: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<ThreadGroupMeta>() == 16);
};

define_plain! {
    /// Process-tree linkage guarded by `LockLevel::ProcessTree` (56 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct ProcessTreeLinks {
        pub parent: Handle<ThreadGroup>,
        pub children: ListHead<ThreadGroup>,
        pub sibling_links: ListLinks<ThreadGroup>,
        pub pgid: u32,
        pub sid: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<ProcessTreeLinks>() == 56);
};

define_plain! {
    /// Thread-group signal and exit state guarded by `LockLevel::ThreadGroupSignal`
    /// (88 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct GroupSignalState {
        pub pending: PendingSignalQueue,
        pub signal_handlers: Handle<SignalHandlers>,
        pub exec_task: Handle<Task>,
        pub exiting: u32,
        pub exit_status: i32,
        pub stopped: u32,
        pub stop_signal: i32,
        /// Monotonic transition counter incremented under `tg_signal_lock` on every
        /// group-stop start and group-stop end so delayed `report_group_continued`
        /// calls cannot report a stale running period.
        pub stop_continue_epoch: u64,
    }
}

const _: () = {
    assert!(core::mem::size_of::<GroupSignalState>() == 88);
};

/// [`GroupSignalState::stopped`]: the group is in a job-control stop.
pub const GROUP_STOPPED: u32 = 1;
/// [`GroupSignalState::stopped`]: a thread dequeued a stop signal and has not yet
/// stopped; generating `SIGCONT` clears it, cancelling that stop.
pub const GROUP_STOP_DEQUEUED: u32 = 2;
/// [`GroupSignalState::stopped`] above this shift: threads of a stopped group that
/// have not stopped yet; the parent is told when it reaches zero.
pub const GROUP_STOP_COUNT_SHIFT: u32 = 8;

/// Per-task job-control stop participation flags (`TaskTables::task_stop_pending`,
/// guarded exclusively by `tg_signal_lock`).
///
/// `TASK_STOP_PENDING`: this thread is counted in `GroupSignalState::stopped`'s
/// remaining-participant counter and has not yet joined the stop or exited.
pub(crate) const TASK_STOP_PENDING: u8 = 1 << 0;
/// `TASK_STOP_SYNTH_SIGSTOP`: `stop_other_threads_locked` set a synthetic bare
/// `SIGSTOP` bit in this task's private pending queue to pull it into the stop.
/// Cleared when the task dequeues `SIGSTOP`, when a real task-directed `SIGSTOP`
/// arrives, or when the stop ends.
pub(crate) const TASK_STOP_SYNTH_SIGSTOP: u8 = 1 << 1;

define_atomic_row! {
    /// Hot per-thread-group atomic summary state (stored cache-line-padded).
    #[derive(Debug)]
    pub struct ThreadGroupAtomics {
        /// Lock-free summary bitset of pending group-directed signals.
        pub pending_summary: AtomicU64,
        /// Hint copy of current `SignalHandlers` handle (authoritative copy is under `tg_signal_lock`).
        pub signal_handlers_hint: AtomicHandle<SignalHandlers>,
        /// Non-zero once group exit has started.
        pub group_exiting: AtomicU32,
        /// Number of currently live tasks in this thread group.
        pub live_tasks: AtomicU32,
        /// Counts events that flush pending `SIGCONT` in the group (stop signals
        /// generated for the group and `sigaction` setting `SIGCONT` to an ignored
        /// disposition); written under `tg_signal_lock`.
        pub stop_generation: AtomicU64,
        /// Task that initiated the current group/ptrace stop (`Handle::INVALID` when
        /// not stopped or when started without a specific task). Written under `tg_signal_lock`.
        pub stop_task: AtomicHandle<Task>,
    }
}

/// Returned when spawning a new task (process leader or cloned thread).
pub struct SpawnedTask {
    pub task: Handle<Task>,
    pub thread_group: Handle<ThreadGroup>,
    pub owner: PrivateOwner<Task>,
    pub tid: u32,
    pub tgid: u32,
}

/// Runtime leaf-locked lookup index from numeric TID/TGID to live handles
/// (rebuilt from table rows on snapshot restore via `rebuild_pid_index`).
#[derive(Debug, Default)]
pub(crate) struct PidIndex {
    pub(crate) tids: HashMap<u32, Handle<Task>>,
    pub(crate) tgids: HashMap<u32, Handle<ThreadGroup>>,
}

#[derive(Debug, Default)]
struct StwGateState {
    stop_active: bool,
    progress_seq: u64,
}

/// Callback invoked strictly outside `LockLevel::ThreadGroupSignal` whenever a
/// signal is queued to a task or thread group (optional observation hook).
pub trait SignalFdNotifier: Send + Sync {
    fn on_signal_queued(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
        signo: i32,
        thread: &RegisteredThread,
    );
}

/// Callback invoked strictly with `held_lock_count() == 0` to drain deferred
/// epoll wakeups produced by task-tier wait-queue notifications (such as
/// per-[`SignalHandlers`] signalfd wakes and teardown `wake_up_pollfree`).
pub trait EpollWakeDrainer: Send + Sync {
    fn drain_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList);
}

/// Complete columnar task, thread-group, signal, wait-table, and futex subsystem.
pub struct TaskTables {
    table_set: TableSet,
    pub(crate) process_tree_lock: GlobalLock,

    // Task table and columns
    pub(crate) tasks: Table<Task>,
    pub(crate) task_meta: FrozenColumn<Task, TaskMeta>,
    task_handles: AtomicColumn<Task, TaskHandles>,
    pub(crate) task_atomics: AtomicColumn<Task, CachePadded<TaskAtomics>>,
    pub(crate) task_ownership: OwnershipColumn<Task>,
    task_general_regs: PrivateColumn<Task, TaskGeneralRegs>,
    task_fp_state: PrivateColumn<Task, TaskFpState>,
    task_restart: PrivateColumn<Task, RestartRecord>,
    task_private: PrivateColumn<Task, TaskPrivateState>,
    pub(crate) task_tg_owner: OwnerColumn<Task, ThreadGroup>,
    pub(crate) task_tg_links: ContainerGuardedColumn<ThreadGroup, Task, ListLinks<Task>>,
    pub(crate) task_pending: ContainerGuardedColumn<ThreadGroup, Task, PendingSignalQueue>,
    pub(crate) task_stop_pending: ContainerGuardedColumn<ThreadGroup, Task, u8>,
    pub(crate) task_identity: AtomicColumn<Task, TaskIdentity>,
    pub(crate) task_caps: AtomicColumn<Task, TaskCaps>,
    pub(crate) task_creds: AtomicColumn<Task, TaskCredsRow>,
    pub(crate) task_cpu: AtomicColumn<Task, TaskCpuTime>,

    // ThreadGroup table and columns
    pub(crate) thread_groups: Table<ThreadGroup>,
    pub(crate) tg_signal_lock: LockColumn<ThreadGroup>,
    pub(crate) tg_meta: FrozenColumn<ThreadGroup, ThreadGroupMeta>,
    pub(crate) tg_tree: GuardedColumn<ThreadGroup, ProcessTreeLinks>,
    pub(crate) tg_lifecycle: GuardedColumn<ThreadGroup, ProcessLifecycleState>,
    pub(crate) tg_tasks: GuardedColumn<ThreadGroup, ListHead<Task>>,
    pub(crate) tg_sig_state: GuardedColumn<ThreadGroup, GroupSignalState>,
    pub(crate) tg_atomics: AtomicColumn<ThreadGroup, CachePadded<ThreadGroupAtomics>>,
    pub(crate) tg_resources: GuardedColumn<ThreadGroup, GroupResources>,
    pub(crate) tg_cpu: AtomicColumn<ThreadGroup, GroupCpuTime>,
    pub(crate) tg_itimers: AtomicColumn<ThreadGroup, GroupItimers>,

    // Shareable SignalHandlers table (`CLONE_SIGHAND`, counted)
    pub(crate) signal_handlers: Table<SignalHandlers>,
    pub(crate) sh_lock: LockColumn<SignalHandlers>,
    sh_refcount: AtomicColumn<SignalHandlers, CachePadded<AtomicU32>>,
    sh_ignored: AtomicColumn<SignalHandlers, CachePadded<AtomicU64>>,
    sh_signalfd_wq: AtomicColumn<SignalHandlers, AtomicHandle<WaitQueue>>,
    pub(crate) sh_actions: GuardedColumn<SignalHandlers, SignalActionTable>,

    // Table-backed pending signal items (`SigInfo`)
    pub(crate) signal_items: Table<SignalQueueItem>,
    pub(crate) si_owner: OwnerColumn<SignalQueueItem, ThreadGroup>,
    pub(crate) si_links:
        ContainerGuardedColumn<ThreadGroup, SignalQueueItem, ListLinks<SignalQueueItem>>,
    pub(crate) si_info: FrozenColumn<SignalQueueItem, QueuedSigInfo>,

    // Runtime per-task waiter table, wait queues, sharded futex table, and unified deferred pool
    pub(crate) waiters: Arc<TaskWaiterTable>,
    pub(crate) wait_table: WaitTable,
    futex_table: FutexTable,
    deferred_pool: Arc<DeferredPool<DeferredItem>>,
    clock_rebase: ClockRebase,

    // Sandbox init (`pid 1`) handle, runtime PID/TID index, ptrace table, and STW coordination gate
    pub(crate) init_tg: AtomicHandle<ThreadGroup>,
    pub(crate) pid_index: RwLock<PidIndex>,
    pub(crate) ptrace: RwLock<HashMap<Handle<ThreadGroup>, crate::process::PtraceState>>,
    /// Per-task extended FP/XSAVE state beyond the 528-byte `TaskFpState` column
    /// (0 bytes on arm64 and FXSAVE-only hosts). Leaf lock: never held across any
    /// other kernel lock or platform call.
    pub(crate) task_fp_ext: RwLock<HashMap<Handle<Task>, FpExtState>>,
    /// Per-task supplementary group IDs (absent when empty so tasks with no
    /// supplementary groups keep zero overhead). Leaf lock.
    pub(crate) task_groups: RwLock<HashMap<Handle<Task>, Vec<u32>>>,
    stw_active_fast: AtomicBool,
    /// Host monotonic time at the last CPU-clock tick (`0`: no ticker, read the host clock).
    pub(crate) coarse_clock: AtomicU64,
    stw_progress_seq_fast: AtomicU64,
    tasks_created: AtomicU64,
    pub(crate) exiting_in_flight: AtomicUsize,
    stw_gate: Mutex<StwGateState>,
    stw_cv: Condvar,

    pub(crate) next_tid: AtomicU32,
    max_rt_pending: AtomicU32,
    has_signalfd_notifier: AtomicBool,
    signalfd_notifier: RwLock<Option<Weak<dyn SignalFdNotifier>>>,
    epoll_drainer: RwLock<Option<Weak<dyn EpollWakeDrainer>>>,
}

impl TaskTables {
    /// Construct a new [`TaskTables`] subsystem backed by `quiescence`.
    pub fn new(quiescence: Arc<QuiescenceDomain>) -> Result<Self, HostError> {
        Self::with_config(quiescence, TableConfig::small())
    }

    /// Construct a new [`TaskTables`] subsystem with an explicit [`TableConfig`].
    pub fn with_config(
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
    ) -> Result<Self, HostError> {
        let table_set = TableSet::new(Arc::clone(&quiescence));
        let process_tree_lock = GlobalLock::new(LockLevel::ProcessTree);

        // ThreadGroup table (created before Task container columns so `tg_signal_lock` exists).
        let thread_groups = table_set.create_table::<ThreadGroup>(config);
        let tg_signal_lock = thread_groups.add_padded_lock_column(LockLevel::ThreadGroupSignal)?;
        let tg_meta = thread_groups.add_frozen_column::<ThreadGroupMeta>()?;
        let tg_tree =
            thread_groups.add_guarded_column::<ProcessTreeLinks>(process_tree_lock.domain())?;
        let tg_lifecycle = thread_groups
            .add_guarded_column::<ProcessLifecycleState>(process_tree_lock.domain())?;
        let tg_tasks =
            thread_groups.add_guarded_column::<ListHead<Task>>(tg_signal_lock.domain())?;
        let tg_sig_state =
            thread_groups.add_guarded_column::<GroupSignalState>(tg_signal_lock.domain())?;
        let tg_atomics = thread_groups.add_atomic_column::<CachePadded<ThreadGroupAtomics>>()?;
        let tg_resources =
            thread_groups.add_guarded_column::<GroupResources>(tg_signal_lock.domain())?;
        let tg_cpu = thread_groups.add_atomic_column::<GroupCpuTime>()?;
        let tg_itimers = thread_groups.add_atomic_column::<GroupItimers>()?;

        // Task table
        let tasks = table_set.create_table::<Task>(config);
        let task_meta = tasks.add_frozen_column::<TaskMeta>()?;
        let task_handles = tasks.add_atomic_column::<TaskHandles>()?;
        let task_atomics = tasks.add_atomic_column::<CachePadded<TaskAtomics>>()?;
        let task_ownership = tasks.add_ownership_column()?;
        let task_general_regs = tasks.add_private_column::<TaskGeneralRegs>()?;
        let task_fp_state = tasks.add_private_column::<TaskFpState>()?;
        let task_restart = tasks.add_private_column::<RestartRecord>()?;
        let task_private = tasks.add_private_column::<TaskPrivateState>()?;
        let task_tg_owner = tasks.add_owner_column(&tg_signal_lock)?;
        let task_tg_links =
            tasks.add_container_guarded_column::<ThreadGroup, ListLinks<Task>>(&tg_signal_lock)?;
        let task_pending = tasks
            .add_container_guarded_column::<ThreadGroup, PendingSignalQueue>(&tg_signal_lock)?;
        let task_stop_pending =
            tasks.add_container_guarded_column::<ThreadGroup, u8>(&tg_signal_lock)?;
        let task_identity = tasks.add_atomic_column::<TaskIdentity>()?;
        let task_caps = tasks.add_atomic_column::<TaskCaps>()?;
        let task_creds = tasks.add_atomic_column::<TaskCredsRow>()?;
        let task_cpu = tasks.add_atomic_column::<TaskCpuTime>()?;

        // Shareable SignalHandlers table (`LockLevel::SignalHandlers` nested inside `ThreadGroupSignal`)
        let signal_handlers = table_set.create_table::<SignalHandlers>(config);
        let sh_lock = signal_handlers.add_padded_lock_column(LockLevel::SignalHandlers)?;
        let sh_refcount = signal_handlers.add_atomic_column::<CachePadded<AtomicU32>>()?;
        let sh_ignored = signal_handlers.add_atomic_column::<CachePadded<AtomicU64>>()?;
        let sh_signalfd_wq = signal_handlers.add_atomic_column::<AtomicHandle<WaitQueue>>()?;
        let sh_actions =
            signal_handlers.add_guarded_column::<SignalActionTable>(sh_lock.domain())?;

        // Table-backed signal queue items (container-guarded by owning ThreadGroup's signal lock)
        let signal_items = table_set.create_table::<SignalQueueItem>(config);
        let si_owner = signal_items.add_owner_column(&tg_signal_lock)?;
        let si_links = signal_items
            .add_container_guarded_column::<ThreadGroup, ListLinks<SignalQueueItem>>(
                &tg_signal_lock,
            )?;
        let si_info = signal_items.add_frozen_column::<QueuedSigInfo>()?;

        let waiters = TaskWaiterTable::new();
        let deferred_pool = Arc::new(DeferredPool::new(Arc::clone(&quiescence))?);
        let wait_table = WaitTable::new(
            &table_set,
            Arc::clone(&waiters),
            Arc::clone(&deferred_pool),
            config,
        )?;
        let futex_table = FutexTable::new(&table_set, config)?;

        Ok(Self {
            table_set,
            process_tree_lock,
            tasks,
            task_meta,
            task_handles,
            task_atomics,
            task_ownership,
            task_general_regs,
            task_fp_state,
            task_restart,
            task_private,
            task_tg_owner,
            task_tg_links,
            task_pending,
            task_stop_pending,
            task_identity,
            task_caps,
            task_creds,
            task_cpu,
            thread_groups,
            tg_signal_lock,
            tg_meta,
            tg_tree,
            tg_lifecycle,
            tg_tasks,
            tg_sig_state,
            tg_atomics,
            tg_resources,
            tg_cpu,
            tg_itimers,
            signal_handlers,
            sh_lock,
            sh_refcount,
            sh_ignored,
            sh_signalfd_wq,
            sh_actions,
            signal_items,
            si_owner,
            si_links,
            si_info,
            waiters,
            wait_table,
            futex_table,
            deferred_pool,
            clock_rebase: ClockRebase::new(),
            init_tg: AtomicHandle::invalid(),
            pid_index: RwLock::new(PidIndex::default()),
            ptrace: RwLock::new(HashMap::new()),
            task_fp_ext: RwLock::new(HashMap::new()),
            task_groups: RwLock::new(HashMap::new()),
            stw_active_fast: AtomicBool::new(false),
            coarse_clock: AtomicU64::new(0),
            stw_progress_seq_fast: AtomicU64::new(0),
            tasks_created: AtomicU64::new(0),
            exiting_in_flight: AtomicUsize::new(0),
            stw_gate: Mutex::new(StwGateState::default()),
            stw_cv: Condvar::new(),
            next_tid: AtomicU32::new(1),
            max_rt_pending: AtomicU32::new(DEFAULT_MAX_RT_PENDING),
            has_signalfd_notifier: AtomicBool::new(false),
            signalfd_notifier: RwLock::new(None),
            epoll_drainer: RwLock::new(None),
        })
    }

    /// Underlying [`QuiescenceDomain`].
    #[inline]
    pub fn quiescence(&self) -> &Arc<QuiescenceDomain> {
        self.table_set.quiescence()
    }

    /// Underlying [`TableSet`].
    #[inline]
    pub fn table_set(&self) -> &TableSet {
        &self.table_set
    }

    /// Underlying [`Table<Task>`].
    #[inline]
    pub fn tasks_table(&self) -> &Table<Task> {
        &self.tasks
    }

    /// Underlying [`Table<ThreadGroup>`].
    #[inline]
    pub fn thread_groups_table(&self) -> &Table<ThreadGroup> {
        &self.thread_groups
    }

    /// Underlying [`Table<SignalHandlers>`].
    #[inline]
    pub fn signal_handlers_table(&self) -> &Table<SignalHandlers> {
        &self.signal_handlers
    }

    /// Underlying [`WaitTable`].
    #[inline]
    pub fn wait_table(&self) -> &WaitTable {
        &self.wait_table
    }

    /// Underlying sharded [`FutexTable`] (`LockLevel::FutexBucket`).
    #[inline]
    pub fn futex_table(&self) -> &FutexTable {
        &self.futex_table
    }

    /// Per-sandbox [`ClockRebase`] state (Package S5a).
    #[inline]
    pub fn clock_rebase(&self) -> &ClockRebase {
        &self.clock_rebase
    }

    /// Read the rebased guest timestamp in nanoseconds for `clock`.
    #[inline]
    pub fn now_nanos(&self, clock: ClockId) -> u64 {
        self.clock_rebase.now_nanos(clock)
    }

    /// Capture current guest clocks at a stop-the-world snapshot safe point.
    #[inline]
    pub fn capture_snapshot_clocks(&self) -> SnapshotClocks {
        self.clock_rebase.capture_snapshot_clocks()
    }

    /// Apply S5a restore clock offsets and optionally shift armed
    /// [`RestartRecord`] deadlines across all currently parked tasks by
    /// `adjust_deadlines`, waking waiters to re-evaluate deadlines.
    ///
    /// Returns the number of parked tasks whose armed `RestartRecord` deadline
    /// was adjusted.
    pub fn rebase_clocks_on_restore(
        &self,
        offsets: ClockOffsets,
        adjust_deadlines: Option<ClockOffsets>,
    ) -> usize {
        self.clock_rebase.set_offsets(offsets);
        let mut adjusted = 0usize;
        if let Some(delta) = adjust_deadlines {
            let mut live_tasks = Vec::new();
            self.tasks.for_each_live(|t| live_tasks.push(t));
            for task in live_tasks {
                if let Some(mut claim) = self.try_claim_task(task)
                    && ClockRebase::adjust_restart_record(
                        self.restart_record_claimed_mut(&mut claim),
                        delta,
                    )
                {
                    adjusted += 1;
                }
            }
        }
        self.waiters.wake_all_for_clock_change();
        adjusted
    }

    /// Current sandbox clone epoch (starts at `1`; incremented on sandbox clone).
    #[inline]
    pub fn sandbox_epoch(&self) -> u64 {
        self.wait_table.sandbox_epoch()
    }

    /// Increment and return the new sandbox clone epoch (Package S5b).
    #[inline]
    pub fn bump_sandbox_epoch(&self) -> u64 {
        self.wait_table.bump_sandbox_epoch()
    }

    /// Atomically advance `sandbox_epoch` in O(1) to strictly exceed both the
    /// current epoch and `min_epoch`, returning `None` on `u64::MAX` overflow.
    #[inline]
    pub fn advance_sandbox_epoch_past(&self, min_epoch: u64) -> Option<u64> {
        self.wait_table.advance_sandbox_epoch_past(min_epoch)
    }

    /// Monotonically raise `sandbox_epoch` to at least `epoch` (used on Resume restore).
    #[inline]
    pub fn sync_sandbox_epoch(&self, epoch: u64) -> u64 {
        self.wait_table.sync_sandbox_epoch(epoch)
    }

    /// Increment `sandbox_epoch` and notify each specified wait queue for a
    /// post-clone eager reset (e.g., reset sockets and epoll watchers).
    pub fn bump_sandbox_epoch_and_notify(
        &self,
        queues: &[Handle<WaitQueue>],
        events: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<(u64, NotifyResult), HostError> {
        let new_epoch = self.wait_table.bump_sandbox_epoch();
        let mut total = NotifyResult::default();
        for &q in queues {
            let r = self
                .wait_table
                .notify_clone_reset(q, events, thread, deferred)?;
            total.task_wakes += r.task_wakes;
            total.deferred_wakes += r.deferred_wakes;
        }
        Ok((new_epoch, total))
    }

    /// Increment `sandbox_epoch` and notify **all** live wait queues in this
    /// sandbox's [`WaitTable`] for post-clone reset hooks.
    pub fn bump_sandbox_epoch_and_notify_all(
        &self,
        events: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<(u64, NotifyResult), HostError> {
        let new_epoch = self.wait_table.bump_sandbox_epoch();
        let res = self
            .wait_table
            .notify_all_queues_clone_reset(events, thread, deferred)?;
        Ok((new_epoch, res))
    }

    /// Shared table-backed deferred work pool.
    #[inline]
    pub fn deferred_pool(&self) -> &Arc<DeferredPool<DeferredItem>> {
        &self.deferred_pool
    }

    /// Runtime per-task waiter directory.
    #[inline]
    pub fn waiters(&self) -> &Arc<TaskWaiterTable> {
        &self.waiters
    }

    /// Configure the maximum number of queued RT signals per queue (`RLIMIT_SIGPENDING`).
    #[inline]
    pub fn set_max_rt_pending(&self, limit: u32) {
        self.max_rt_pending.store(limit, Ordering::Release);
    }

    /// Read the configured RT signal queue cap.
    #[inline]
    pub fn max_rt_pending(&self) -> u32 {
        self.max_rt_pending.load(Ordering::Acquire)
    }

    /// Snapshot every currently alive (`TASK_FLAG_ALIVE` and not `TASK_FLAG_EXITING`)
    /// task handle in the task table.
    pub fn alive_tasks(&self) -> Vec<Handle<Task>> {
        let mut out = Vec::new();
        self.tasks.for_each_live(|h| {
            if let Some(a) = self.task_atomics.get_guarded(&self.tasks, h) {
                let flags = a.state_flags.load(Ordering::Acquire);
                if (flags & TASK_FLAG_ALIVE) != 0 && (flags & TASK_FLAG_EXITING) == 0 {
                    out.push(h);
                }
            }
        });
        out
    }

    #[inline]
    pub(crate) fn insert_tid_index(&self, tid: u32, task: Handle<Task>) {
        self.pid_index.write().unwrap().tids.insert(tid, task);
    }

    #[inline]
    pub(crate) fn remove_tid_index(&self, tid: u32) {
        self.pid_index.write().unwrap().tids.remove(&tid);
    }

    #[inline]
    pub(crate) fn insert_tgid_index(&self, tgid: u32, tg: Handle<ThreadGroup>) {
        self.pid_index.write().unwrap().tgids.insert(tgid, tg);
    }

    #[inline]
    pub(crate) fn remove_tgid_index(&self, tgid: u32) {
        self.pid_index.write().unwrap().tgids.remove(&tgid);
    }

    #[inline]
    pub(crate) fn tasks_created(&self) -> u64 {
        self.tasks_created.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn exiting_in_flight(&self) -> usize {
        self.exiting_in_flight.load(Ordering::SeqCst)
    }

    #[inline]
    pub(crate) fn set_stw_active(&self, active: bool) {
        let mut st = self.stw_gate.lock().unwrap_or_else(|e| e.into_inner());
        st.stop_active = active;
        self.stw_active_fast.store(active, Ordering::Release);
        st.progress_seq = st.progress_seq.wrapping_add(1);
        self.stw_progress_seq_fast
            .store(st.progress_seq, Ordering::Release);
        self.stw_cv.notify_all();
    }

    #[inline]
    pub(crate) fn is_stw_active(&self) -> bool {
        self.stw_active_fast.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn stw_progress_seq(&self) -> u64 {
        self.stw_progress_seq_fast.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn notify_stw_progress(&self) {
        let mut st = self.stw_gate.lock().unwrap_or_else(|e| e.into_inner());
        st.progress_seq = st.progress_seq.wrapping_add(1);
        self.stw_progress_seq_fast
            .store(st.progress_seq, Ordering::Release);
        self.stw_cv.notify_all();
    }

    #[inline]
    pub(crate) fn wait_stw_progress(&self, observed_seq: u64, timeout: Duration) {
        let st = self.stw_gate.lock().unwrap_or_else(|e| e.into_inner());
        if st.progress_seq != observed_seq {
            return;
        }
        let _ = self
            .stw_cv
            .wait_timeout(st, timeout)
            .unwrap_or_else(|e| e.into_inner());
    }

    pub(crate) fn clear_all_task_stop_flags(&self) {
        let mut live = Vec::new();
        self.tasks.for_each_live(|h| live.push(h));
        for h in live {
            if let Some(a) = self.task_atomics.get_guarded(&self.tasks, h) {
                a.state_flags
                    .fetch_and(!TASK_FLAG_STOP_REQUESTED, Ordering::AcqRel);
            }
        }
        self.notify_stw_progress();
    }

    // =========================================================================
    // 1. Process / Task Lifecycle & Process Tree
    // =========================================================================

    /// Spawn the sandbox's initial process (`PID 1` / `TID 1`) with a fresh
    /// `SignalHandlers` table (`SIG_DFL` for all signals).
    pub fn spawn_init_process(
        &self,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let sh = self.alloc_signal_handlers(SignalActionTable::default(), thread)?;
        let spawned =
            self.spawn_process_inner(Handle::INVALID, sh, SIGCHLD, thread, handles, SigSet::EMPTY)?;
        let prev = self.init_tg.load(Ordering::Acquire);
        if !prev.is_valid() || !self.thread_groups.is_live(prev) {
            let _ = self.init_tg.compare_exchange(
                prev,
                spawned.thread_group,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        Ok(spawned)
    }

    /// Start a fresh program requested by the sandbox supervisor. PID 1 supplies
    /// resource limits and parentage; the caller supplies fresh files, MM and registers.
    pub fn spawn_exec_process(
        &self,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let parent = self.init_thread_group();
        if !parent.is_valid() || self.is_group_exiting(parent) {
            return Err(HostError::NotFound);
        }
        let handlers = self.alloc_signal_handlers(SignalActionTable::default(), thread)?;
        self.spawn_process_inner(parent, handlers, 0, thread, handles, SigSet::EMPTY)
    }

    /// Spawn a new child process (`ThreadGroup`) under `parent_tg`.
    ///
    /// - When `share_sighand` is `true` (`CLONE_SIGHAND` without `CLONE_THREAD`),
    ///   increments the refcount on `parent_tg`'s [`SignalHandlers`] and shares
    ///   the same row.
    /// - When `share_sighand` is `false` (normal `fork`), snapshots `parent_tg`'s
    ///   actions into a fresh [`SignalHandlers`] row.
    pub fn clone_process(
        &self,
        parent_tg: Handle<ThreadGroup>,
        share_sighand: bool,
        inherited_blocked: SigSet,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        self.clone_process_with_exit_signal(
            parent_tg,
            share_sighand,
            false,
            SIGCHLD,
            inherited_blocked,
            thread,
            handles,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn clone_process_with_exit_signal(
        &self,
        parent_tg: Handle<ThreadGroup>,
        share_sighand: bool,
        clear_sighand: bool,
        exit_signal: i32,
        inherited_blocked: SigSet,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let sh = {
            let tg_guard = self
                .tg_signal_lock
                .read(&self.thread_groups, parent_tg)
                .ok_or(HostError::NotFound)?;
            let parent_sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            if share_sighand {
                self.inc_signal_handlers_ref(parent_sh)
                    .ok_or(HostError::NotFound)?;
                parent_sh
            } else {
                let sh_guard = self
                    .sh_lock
                    .read(&self.signal_handlers, parent_sh)
                    .ok_or(HostError::NotFound)?;
                let mut copied = *sh_guard.read(&self.sh_actions);
                drop(sh_guard);
                drop(tg_guard);
                if clear_sighand {
                    copied = copied.reset_for_execve();
                }
                self.alloc_signal_handlers(copied, thread)?
            }
        };

        self.spawn_process_inner(
            parent_tg,
            sh,
            exit_signal,
            thread,
            handles,
            inherited_blocked,
        )
    }

    /// Spawn a new thread (`CLONE_THREAD`) inside an existing `ThreadGroup`.
    pub fn clone_thread(
        &self,
        tg: Handle<ThreadGroup>,
        inherited_blocked: SigSet,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let tgid = {
            let pin = thread.pin();
            self.tg_meta
                .get(&pin, &self.thread_groups, tg)
                .ok_or(HostError::NotFound)?
                .tgid
        };
        let tid = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let eff_blocked = inherited_blocked.without_uncatchable();

        let mut task_draft = self.tasks.alloc_draft(thread)?;
        self.init_task_draft(&mut task_draft, tg, tid, tgid, handles, eff_blocked);

        // Validate liveness and exiting state under ProcessTree -> ThreadGroupSignal
        // BEFORE publishing the draft so an aborted `clone_thread` never exposes a
        // transient live task handle.
        let task = {
            let pt_guard = self.process_tree_lock.write();
            let alive = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                .is_some_and(|lc| lc.state == PROC_STATE_ALIVE);
            if !alive {
                drop(pt_guard);
                drop(task_draft);
                return Err(HostError::NotFound);
            }
            let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                drop(pt_guard);
                drop(task_draft);
                return Err(HostError::NotFound);
            };
            // Reject spawning new threads once group exit (`exit_group` / fatal signal)
            // has begun so a concurrent `clone_thread` cannot race past `initiate_group_exit`.
            if tg_guard.read(&self.tg_sig_state).exiting != 0 {
                drop(tg_guard);
                drop(pt_guard);
                drop(task_draft);
                return Err(HostError::NotFound);
            }
            let task = task_draft.publish();
            self.tasks_created.fetch_add(1, Ordering::Release);
            self.waiters.bind_task(task);
            let mut list = *tg_guard.read(&self.tg_tasks);
            list.push_back_container(
                &mut tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                &self.task_tg_links,
                task,
            );
            *tg_guard.write(&self.tg_tasks) = list;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.live_tasks.fetch_add(1, Ordering::AcqRel);
            }
            task
        };

        self.insert_tid_index(tid, task);

        let owner = self
            .task_ownership
            .bind_owner(&self.tasks, task)
            .expect("fresh task must bind PrivateOwner");

        Ok(SpawnedTask {
            task,
            thread_group: tg,
            owner,
            tid,
            tgid,
        })
    }

    pub(crate) fn spawn_process_inner(
        &self,
        parent_tg: Handle<ThreadGroup>,
        sh: Handle<SignalHandlers>,
        exit_signal: i32,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
        inherited_blocked: SigSet,
    ) -> Result<SpawnedTask, HostError> {
        let tid = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let tgid = tid;
        let eff_blocked = inherited_blocked.without_uncatchable();
        let mut resources = if parent_tg.is_valid() {
            self.group_resources(parent_tg)
        } else {
            None
        }
        .unwrap_or_else(GroupResources::linux_default);
        resources.flags &= !crate::resources::GROUP_FLAG_DID_EXEC;

        let mut tg_draft = match self.thread_groups.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.release_signal_handlers_direct(sh, thread);
                return Err(e);
            }
        };
        let mut task_draft = match self.tasks.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                drop(tg_draft);
                self.release_signal_handlers_direct(sh, thread);
                return Err(e);
            }
        };

        let tg_preview = tg_draft.preview_handle();
        let task_preview = task_draft.preview_handle();

        self.tg_meta.init(
            &mut tg_draft,
            ThreadGroupMeta {
                leader: task_preview,
                tgid,
                _pad: 0,
            },
        );
        self.tg_tree.init(
            &mut tg_draft,
            ProcessTreeLinks {
                parent: parent_tg,
                children: ListHead::empty(),
                sibling_links: ListLinks::unlinked(),
                pgid: tgid,
                sid: tgid,
            },
        );
        self.tg_lifecycle.init(
            &mut tg_draft,
            ProcessLifecycleState {
                child_wait_queue: Handle::INVALID,
                group_exit_wait_queue: Handle::INVALID,
                parent_task: Handle::INVALID,
                exit_signal,
                wait_status: 0,
                state: PROC_STATE_ALIVE,
                wait_event_flags: 0,
                stop_signal: 0,
                is_child_subreaper: 0,
                tgid,
                wait_status_explicit: 0,
            },
        );
        self.tg_tasks.init(&mut tg_draft, ListHead::empty());
        self.tg_sig_state.init(
            &mut tg_draft,
            GroupSignalState {
                pending: PendingSignalQueue::zeroed(),
                signal_handlers: sh,
                exec_task: Handle::INVALID,
                exiting: 0,
                exit_status: 0,
                stopped: 0,
                stop_signal: 0,
                stop_continue_epoch: 0,
            },
        );
        self.tg_atomics.init(&tg_draft, |a| {
            a.pending_summary.store(0, Ordering::Relaxed);
            a.signal_handlers_hint.store(sh, Ordering::Relaxed);
            a.group_exiting.store(0, Ordering::Relaxed);
            a.live_tasks.store(1, Ordering::Relaxed);
        });
        self.tg_resources.init(&mut tg_draft, resources);
        self.tg_cpu.init(&tg_draft, |c| {
            c.dead_total.store(0, Ordering::Relaxed);
            c.dead_user.store(0, Ordering::Relaxed);
            c.children_total.store(0, Ordering::Relaxed);
            c.children_user.store(0, Ordering::Relaxed);
        });
        self.tg_itimers.init(&tg_draft, |t| {
            for w in [
                &t.real_expiry,
                &t.real_interval,
                &t.virt_expiry,
                &t.virt_interval,
                &t.prof_expiry,
                &t.prof_interval,
            ] {
                w.store(0, Ordering::Relaxed);
            }
        });

        self.init_task_draft(&mut task_draft, tg_preview, tid, tgid, handles, eff_blocked);

        // Validate parent liveness under `ProcessTree` BEFORE publishing drafts so a live
        // child can never attach to a zombie/reaped parent, and clean up `sh` on abort.
        let (tg, task) = {
            let mut pt_guard = self.process_tree_lock.write();
            let parent_pgid_sid = if parent_tg.is_valid() {
                let parent_alive = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .is_some_and(|lc| lc.state == PROC_STATE_ALIVE);
                if !parent_alive {
                    drop(pt_guard);
                    drop(task_draft);
                    drop(tg_draft);
                    self.release_signal_handlers_direct(sh, thread);
                    return Err(HostError::NotFound);
                }
                let Some(parent_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .copied()
                else {
                    drop(pt_guard);
                    drop(task_draft);
                    drop(tg_draft);
                    self.release_signal_handlers_direct(sh, thread);
                    return Err(HostError::NotFound);
                };
                Some((parent_links.pgid, parent_links.sid))
            } else {
                None
            };

            let tg = tg_draft.publish();
            let task = task_draft.publish();
            self.tasks_created.fetch_add(1, Ordering::Release);
            debug_assert_eq!(tg, tg_preview);
            debug_assert_eq!(task, task_preview);

            self.waiters.bind_task(task);

            if let Some((pgid, sid)) = parent_pgid_sid {
                if let Some(child_links) =
                    self.tg_tree
                        .write_with(&mut pt_guard, &self.thread_groups, tg)
                {
                    child_links.pgid = pgid;
                    child_links.sid = sid;
                }
                self.append_child_locked(&mut pt_guard, parent_tg, tg);
            }

            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .expect("fresh thread group must lock");
            let mut list = *tg_guard.read(&self.tg_tasks);
            list.push_back_container(
                &mut tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                &self.task_tg_links,
                task,
            );
            *tg_guard.write(&self.tg_tasks) = list;
            (tg, task)
        };

        self.insert_tgid_index(tgid, tg);
        self.insert_tid_index(tid, task);

        let owner = self
            .task_ownership
            .bind_owner(&self.tasks, task)
            .expect("fresh task must bind PrivateOwner");

        Ok(SpawnedTask {
            task,
            thread_group: tg,
            owner,
            tid,
            tgid,
        })
    }

    fn init_task_draft(
        &self,
        draft: &mut rvisor_kernel_table::DraftSlot<'_, Task>,
        tg: Handle<ThreadGroup>,
        tid: u32,
        tgid: u32,
        handles: TaskHandleSet,
        blocked: SigSet,
    ) {
        self.task_meta.init(
            draft,
            TaskMeta {
                thread_group: tg,
                tid,
                tgid,
            },
        );
        self.task_handles.init(draft, |h| {
            h.address_space
                .store(handles.address_space, Ordering::Relaxed);
            h.fd_table.store(handles.fd_table, Ordering::Relaxed);
            h.fs_context.store(handles.fs_context, Ordering::Relaxed);
            h.credentials.store(handles.credentials, Ordering::Relaxed);
            h.namespace.store(handles.namespace, Ordering::Relaxed);
        });
        self.task_atomics.init(draft, |a| {
            a.pending_summary.store(0, Ordering::Relaxed);
            a.blocked_mask.store(blocked.0, Ordering::Relaxed);
            a.held_mask.store(blocked.0, Ordering::Relaxed);
            a.state_flags.store(TASK_FLAG_ALIVE, Ordering::Relaxed);
            a.exit_code.store(0, Ordering::Relaxed);
            a.robust_list_head.store(0, Ordering::Relaxed);
            a.robust_list_len.store(0, Ordering::Relaxed);
        });
        self.task_general_regs
            .init(draft, TaskGeneralRegs::zeroed());
        self.task_fp_state.init(draft, TaskFpState::zeroed());
        self.task_restart.init(draft, RestartRecord::zeroed());
        let mut priv_state = TaskPrivateState::initial();
        priv_state.blocked_mask = blocked.0;
        self.task_private.init(draft, priv_state);
        self.task_tg_links.init(draft, ListLinks::unlinked());
        self.task_pending.init(draft, PendingSignalQueue::zeroed());
        self.task_stop_pending.init(draft, 0);
        self.task_identity.init(draft, |id| {
            id.comm_lo.store(0, Ordering::Relaxed);
            id.comm_hi.store(0, Ordering::Relaxed);
            id.pdeathsig.store(0, Ordering::Relaxed);
            id.flags.store(0, Ordering::Relaxed);
            id.cpu_affinity.store(0, Ordering::Relaxed);
        });
        self.task_caps.init(draft, |c| {
            c.effective
                .store(CapSets::ROOT.effective, Ordering::Relaxed);
            c.permitted
                .store(CapSets::ROOT.permitted, Ordering::Relaxed);
            c.inheritable
                .store(CapSets::ROOT.inheritable, Ordering::Relaxed);
            c.bounding.store(CapSets::ROOT.bounding, Ordering::Relaxed);
            c.ambient.store(CapSets::ROOT.ambient, Ordering::Relaxed);
        });
        self.task_creds.init(draft, |c| {
            c.store(TaskCredentials::ROOT, Ordering::Relaxed);
        });
        self.task_cpu.init(draft, |c| {
            c.total.store(0, Ordering::Relaxed);
            c.user.store(0, Ordering::Relaxed);
        });
    }

    /// Exit a task cleanly, freeing its private pending signal queue and
    /// unlinking it from its [`ThreadGroup`].
    ///
    /// When this is the last live task in the thread group, transitions the
    /// group to zombie (`wstatus = (exit_code & 0xff) << 8`), reparents any
    /// surviving children to init/subreaper, wakes the parent's `wait4` queue,
    /// and delivers `exit_signal` (`SIGCHLD`).
    ///
    /// Returns `true` if this was the last live task in the thread group.
    pub fn exit_task(
        &self,
        owner: PrivateOwner<Task>,
        exit_code: i32,
        thread: &RegisteredThread,
    ) -> bool {
        self.exit_task_with_status(owner, ExitStatus::Normal(exit_code), thread)
            .was_last_in_group
    }

    /// Initiate group exit (`exit_group` or fatal signal), recording `exit_status`
    /// and waking all sibling tasks in `tg` that are blocked in interruptible waits.
    pub fn initiate_group_exit(&self, tg: Handle<ThreadGroup>, exit_status: i32) {
        let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
            return;
        };
        {
            let st = tg_guard.write(&self.tg_sig_state);
            if st.exiting == 0 {
                st.exiting = 1;
                st.exit_status = exit_status;
            }
        }
        if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
            a.group_exiting.store(1, Ordering::Release);
        }
        let head = tg_guard.read(&self.tg_tasks).head;
        let mut cur = head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if self
                .task_stop_pending
                .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .is_ok_and(|&f| f != 0)
            {
                *self.task_stop_pending.write(
                    &mut tg_guard,
                    &self.task_tg_owner,
                    &self.tasks,
                    cur,
                ) = 0;
            }
            let _ = self.waiters.wake_signal(cur);
            cur = next;
        }
    }

    /// Claim `tg` for a multi-threaded `execve` by `task` under `tg_signal_lock`
    /// (Linux `signal_struct::group_exec_task`). Returns `false` if another thread
    /// already claimed `tg` or the group is already exiting.
    pub fn begin_group_exec(&self, tg: Handle<ThreadGroup>, task: Handle<Task>) -> bool {
        let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
            return false;
        };
        let st = tg_guard.write(&self.tg_sig_state);
        if st.exiting != 0 || st.exec_task.is_valid() {
            return false;
        }
        st.exec_task = task;
        true
    }

    /// Release the `execve` claim on `tg` once de-threading completes or aborts.
    /// Returns `true` if a claim was active and cleared.
    pub fn end_group_exec(&self, tg: Handle<ThreadGroup>) -> bool {
        let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
            return false;
        };
        let st = tg_guard.write(&self.tg_sig_state);
        if !st.exec_task.is_valid() {
            return false;
        }
        st.exec_task = Handle::INVALID;
        // If a stop started before de-threading, recompute the remaining count from
        // the live threads still marked `TASK_STOP_PENDING` so the surviving exec
        // owner completes the stop once it stops.
        if st.stopped & GROUP_STOPPED != 0 {
            let mut remaining_pending = 0u32;
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                if self
                    .task_stop_pending
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .is_ok_and(|&f| (f & TASK_STOP_PENDING) != 0)
                {
                    remaining_pending += 1;
                }
                cur = self
                    .task_tg_links
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
            let st = tg_guard.write(&self.tg_sig_state);
            let low = st.stopped & ((1 << GROUP_STOP_COUNT_SHIFT) - 1);
            st.stopped = low | (remaining_pending << GROUP_STOP_COUNT_SHIFT);
        }
        true
    }

    /// The task currently claiming `tg` for `execve`, if any.
    pub fn group_exec_task(&self, tg: Handle<ThreadGroup>) -> Option<Handle<Task>> {
        let tg_guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        let task = tg_guard.read(&self.tg_sig_state).exec_task;
        task.is_valid().then_some(task)
    }

    /// Reap an exited [`ThreadGroup`], unlinking it from the process tree,
    /// draining group-pending signals, destroying its lifecycle wait queues,
    /// and releasing its [`SignalHandlers`] ref onto `deferred` if the refcount
    /// reaches zero.
    pub fn reap_thread_group(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<bool, HostError> {
        let mut items_to_free = Vec::new();
        let (old_sh, wqs_to_destroy, tgid_to_remove) = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
            else {
                return Ok(false);
            };
            let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
            else {
                return Ok(false);
            };
            // Refuse double-reap (`PROC_STATE_REAPED`) and refuse reaping a live
            // thread group (`PROC_STATE_ALIVE`) whose tasks have not exited/reparented.
            if lc.state != crate::process::PROC_STATE_ZOMBIE {
                return Ok(false);
            }
            let tgid_to_remove = lc.tgid;
            let wqs_to_destroy = (lc.child_wait_queue, lc.group_exit_wait_queue);
            lc.child_wait_queue = Handle::INVALID;
            lc.group_exit_wait_queue = Handle::INVALID;
            lc.state = crate::process::PROC_STATE_REAPED;
            // Unlink from parent's children list.
            if links.parent.is_valid() {
                self.unlink_child_locked(&mut pt_guard, links.parent, tg);
            }

            let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                return Ok(false);
            };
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
            let old_sh = st.signal_handlers;
            st.signal_handlers = Handle::INVALID;
            (old_sh, wqs_to_destroy, tgid_to_remove)
        };

        for item in items_to_free {
            let _ = self.signal_items.free(thread, item);
        }
        if wqs_to_destroy.0.is_valid() {
            let _ = self.wait_table.destroy_queue(wqs_to_destroy.0, thread);
        }
        if wqs_to_destroy.1.is_valid() {
            let _ = self.wait_table.destroy_queue(wqs_to_destroy.1, thread);
        }
        if old_sh.is_valid() {
            self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred)?;
        }
        if tgid_to_remove != 0 {
            self.remove_tgid_index(tgid_to_remove);
        }
        Ok(self.thread_groups.free(thread, tg))
    }

    // =========================================================================
    // 2. Metadata, Higher-Kind Handles, Private Columns, and Ownership Protocol
    // =========================================================================

    /// Read immutable [`TaskMeta`] lock-free under an [`OnlinePin`].
    #[inline]
    pub fn task_meta(&self, thread: &RegisteredThread, task: Handle<Task>) -> Option<TaskMeta> {
        let pin = thread.pin();
        self.task_meta.get(&pin, &self.tasks, task).copied()
    }

    /// Read immutable [`ThreadGroupMeta`] lock-free under an [`OnlinePin`].
    #[inline]
    pub fn thread_group_meta(
        &self,
        thread: &RegisteredThread,
        tg: Handle<ThreadGroup>,
    ) -> Option<ThreadGroupMeta> {
        let pin = thread.pin();
        self.tg_meta.get(&pin, &self.thread_groups, tg).copied()
    }

    /// Read a task's current higher-kind handles (`AddressSpace`, `FdTable`,
    /// `FsContext`, `Credentials`, `Namespace`) lock-free.
    pub fn task_handles(
        &self,
        thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Option<TaskHandleSet> {
        let pin = thread.pin();
        let h = self.task_handles.get(&pin, &self.tasks, task)?;
        Some(TaskHandleSet {
            address_space: h.address_space.load(Ordering::Acquire),
            fd_table: h.fd_table.load(Ordering::Acquire),
            fs_context: h.fs_context.load(Ordering::Acquire),
            credentials: h.credentials.load(Ordering::Acquire),
            namespace: h.namespace.load(Ordering::Acquire),
        })
    }

    /// Atomically swap a task's [`AddressSpace`] handle (e.g. on `execve`),
    /// returning the previous handle.
    pub fn swap_address_space(
        &self,
        task: Handle<Task>,
        new_as: Handle<AddressSpace>,
    ) -> Option<Handle<AddressSpace>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.address_space.swap(new_as, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`FdTable`] handle, returning the previous handle.
    pub fn swap_fd_table(
        &self,
        task: Handle<Task>,
        new_fd: Handle<FdTable>,
    ) -> Option<Handle<FdTable>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.fd_table.swap(new_fd, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`FsContext`] handle, returning the previous handle.
    pub fn swap_fs_context(
        &self,
        task: Handle<Task>,
        new_fs: Handle<FsContext>,
    ) -> Option<Handle<FsContext>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.fs_context.swap(new_fs, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`Credentials`] handle, returning the previous handle.
    pub fn swap_credentials(
        &self,
        task: Handle<Task>,
        new_cred: Handle<Credentials>,
    ) -> Option<Handle<Credentials>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.credentials.swap(new_cred, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`Namespace`] handle, returning the previous handle.
    pub fn swap_namespace(
        &self,
        task: Handle<Task>,
        new_ns: Handle<Namespace>,
    ) -> Option<Handle<Namespace>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.namespace.swap(new_ns, Ordering::AcqRel))
    }

    /// Inspect a task's atomic [`OwnershipState`] (`Unbound`/`Running`/`Parked`/`Claimed`).
    #[inline]
    pub fn ownership_state(&self, task: Handle<Task>) -> Option<OwnershipState> {
        self.task_ownership.state_of(&self.tasks, task)
    }

    /// Park a task's private-row ownership (`Running -> Parked`, `Release`).
    #[inline]
    pub fn park_owner(&self, owner: PrivateOwner<Task>) -> ParkedOwner<Task> {
        owner.park(&self.task_ownership, &self.tasks)
    }

    /// Try once to win back a parked task's private-row ownership (`Parked -> Running`).
    #[inline]
    pub fn try_resume_owner(
        &self,
        parked: ParkedOwner<Task>,
    ) -> Result<PrivateOwner<Task>, ParkedOwner<Task>> {
        parked.try_resume(&self.task_ownership, &self.tasks)
    }

    /// Win back a parked task's private-row ownership (`Parked -> Running`),
    /// waiting until any active [`ClaimedPrivateGuard`] drops.
    #[inline]
    pub fn resume_owner(&self, parked: ParkedOwner<Task>) -> PrivateOwner<Task> {
        parked.resume(&self.task_ownership, &self.tasks)
    }

    /// Attempt to claim a `Parked` task's private row (`Parked -> Claimed`) from
    /// another thread (tracer, `/proc`, snapshot).
    ///
    /// Returns `None` while the task is `Running` (including while offline for
    /// quiescence in guest execution or a wait!) or already `Claimed`.
    #[inline]
    pub fn try_claim_task(&self, task: Handle<Task>) -> Option<ClaimedPrivateGuard<'_, Task>> {
        self.task_ownership.try_claim(&self.tasks, task)
    }

    /// Check for a pending stop request and, if set, transition private-row
    /// ownership `Running -> Parked`, park on [`QuiescenceDomain`] until
    /// [`Self::unpark_all`] / [`WorldStoppedGuard::resume`](crate::WorldStoppedGuard::resume),
    /// then win ownership back (`Parked -> Running`).
    ///
    /// Returns `(owner, did_park)`.
    pub fn park_if_stop_requested(
        &self,
        owner: PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> (PrivateOwner<Task>, bool) {
        let task = owner.handle();
        if !thread.is_park_requested()
            && !self.is_task_stop_requested(task)
            && !self.is_stw_active()
        {
            return (owner, false);
        }
        self.cpu_clock_stop(task);
        let parked = self.park_owner(owner);
        loop {
            self.waiters.set_parked_for_stop(task, true);
            self.notify_stw_progress();
            if thread.is_park_requested() {
                thread.park_with(|| {});
            }
            {
                let mut st = self.stw_gate.lock().unwrap_or_else(|e| e.into_inner());
                if thread.is_park_requested() {
                    continue;
                }
                if st.stop_active || self.is_task_stop_requested(task) {
                    let domain = Arc::clone(thread.domain());
                    let _offline = thread.go_offline();
                    while (st.stop_active || self.is_task_stop_requested(task))
                        && !domain.is_park_requested()
                    {
                        st = self.stw_cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    drop(_offline);
                    if st.stop_active
                        || thread.is_park_requested()
                        || self.is_task_stop_requested(task)
                    {
                        continue;
                    }
                }
                self.waiters.set_parked_for_stop(task, false);
            }
            let owner = self.resume_owner(parked);
            self.cpu_clock_start(task);
            return (owner, true);
        }
    }

    // --- Owner accessors for private columns (zero atomic overhead while Running) ---

    #[inline]
    pub fn general_regs<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a TaskGeneralRegs {
        self.task_general_regs.get(owner)
    }

    #[inline]
    pub fn general_regs_mut<'a>(
        &'a self,
        owner: &'a mut PrivateOwner<Task>,
    ) -> &'a mut TaskGeneralRegs {
        self.task_general_regs.get_mut(owner)
    }

    #[inline]
    pub fn fp_state<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a TaskFpState {
        self.task_fp_state.get(owner)
    }

    #[inline]
    pub fn fp_state_mut<'a>(&'a self, owner: &'a mut PrivateOwner<Task>) -> &'a mut TaskFpState {
        self.task_fp_state.get_mut(owner)
    }

    /// Load architecture `(Regs, FpState)` values from the separate
    /// general-register and FP-state columns.
    #[inline]
    pub fn load_regs(&self, owner: &PrivateOwner<Task>) -> (Regs, FpState) {
        combine_regs(
            *self.task_general_regs.get(owner),
            *self.task_fp_state.get(owner),
        )
    }

    /// Store architecture `(Regs, FpState)` values into the separate
    /// general-register and FP-state columns.
    #[inline]
    pub fn store_regs(&self, owner: &mut PrivateOwner<Task>, regs: Regs, fp: FpState) {
        let (general, fp) = split_regs(regs, fp);
        *self.task_general_regs.get_mut(owner) = general;
        *self.task_fp_state.get_mut(owner) = fp;
    }

    /// Store only `GeneralRegs` without touching the separate FP-state column.
    #[inline]
    pub fn store_general_regs(&self, owner: &mut PrivateOwner<Task>, general: GeneralRegs) {
        *self.task_general_regs.get_mut(owner) = TaskGeneralRegs::from_arch(general);
    }

    /// Store only `FpState` into the separate FP-state column.
    #[inline]
    pub fn store_fp_state(&self, owner: &mut PrivateOwner<Task>, fp: FpState) {
        *self.task_fp_state.get_mut(owner) = TaskFpState::from_arch(fp);
    }

    /// Read a task's extended FP/XSAVE state (bytes `512..size` + `feature_mask`),
    /// returning `None` on arm64, FXSAVE-only hosts, or freshly initialized tasks.
    #[inline]
    pub fn fp_ext_state(&self, owner: &PrivateOwner<Task>) -> Option<FpExtState> {
        let map = self.task_fp_ext.read().unwrap();
        map.get(&owner.handle()).cloned()
    }

    /// Read a claimed task's extended FP/XSAVE state (used by snapshot capture).
    #[inline]
    pub fn fp_ext_state_claimed(
        &self,
        claim: &ClaimedPrivateGuard<'_, Task>,
    ) -> Option<FpExtState> {
        let map = self.task_fp_ext.read().unwrap();
        map.get(&claim.handle()).cloned()
    }

    /// Install or clear a task's extended FP/XSAVE state. Passing `None` or an
    /// empty `tail` removes the entry so tasks without extended state occupy 0 bytes.
    #[inline]
    pub fn set_fp_ext_state(&self, owner: &mut PrivateOwner<Task>, ext: Option<FpExtState>) {
        let task = owner.handle();
        match ext {
            Some(ext) if !ext.tail.is_empty() => {
                self.task_fp_ext.write().unwrap().insert(task, ext);
            }
            _ => {
                self.remove_fp_ext_state_by_handle(task);
            }
        }
    }

    /// Clear a task's extended FP/XSAVE state (e.g. on `execve` or signal handler entry).
    #[inline]
    pub fn clear_fp_ext_state(&self, owner: &mut PrivateOwner<Task>) {
        self.remove_fp_ext_state_by_handle(owner.handle());
    }

    /// Remove any extended FP/XSAVE entry for `task` (called on task teardown/free).
    #[inline]
    pub(crate) fn remove_fp_ext_state_by_handle(&self, task: Handle<Task>) {
        // Fast path: avoid taking the write lock when the map has no entry for `task`
        // (always true on arm64 and FXSAVE-only hosts).
        if !self.task_fp_ext.read().unwrap().contains_key(&task) {
            return;
        }
        self.task_fp_ext.write().unwrap().remove(&task);
    }

    /// Number of tasks currently storing out-of-line extended FP/XSAVE state.
    #[inline]
    pub fn fp_ext_entry_count(&self) -> usize {
        self.task_fp_ext.read().unwrap().len()
    }

    #[inline]
    pub fn restart_record<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a RestartRecord {
        self.task_restart.get(owner)
    }

    #[inline]
    pub fn restart_record_mut<'a>(
        &'a self,
        owner: &'a mut PrivateOwner<Task>,
    ) -> &'a mut RestartRecord {
        self.task_restart.get_mut(owner)
    }

    #[inline]
    pub fn private_state<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a TaskPrivateState {
        self.task_private.get(owner)
    }

    #[inline]
    pub fn private_state_mut<'a>(
        &'a self,
        owner: &'a mut PrivateOwner<Task>,
    ) -> &'a mut TaskPrivateState {
        self.task_private.get_mut(owner)
    }

    // --- Claimed accessors for tracer / `/proc` / snapshot threads ---

    #[inline]
    pub fn general_regs_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a TaskGeneralRegs {
        self.task_general_regs.get_claimed(claim)
    }

    #[inline]
    pub fn general_regs_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut TaskGeneralRegs {
        self.task_general_regs.get_claimed_mut(claim)
    }

    #[inline]
    pub fn fp_state_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a TaskFpState {
        self.task_fp_state.get_claimed(claim)
    }

    #[inline]
    pub fn fp_state_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut TaskFpState {
        self.task_fp_state.get_claimed_mut(claim)
    }

    #[inline]
    pub fn restart_record_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a RestartRecord {
        self.task_restart.get_claimed(claim)
    }

    #[inline]
    pub fn restart_record_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut RestartRecord {
        self.task_restart.get_claimed_mut(claim)
    }

    #[inline]
    pub fn private_state_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a TaskPrivateState {
        self.task_private.get_claimed(claim)
    }

    #[inline]
    pub fn private_state_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut TaskPrivateState {
        self.task_private.get_claimed_mut(claim)
    }

    /// Drain the task's private table-backed [`DeferredList`] with zero kernel
    /// locks held (`held_lock_count() == 0`).
    ///
    /// Automatically frees any `DeferredAction::ReleaseSignalHandlers` rows
    /// and invokes `on_action` for every remaining action (`EpollWake`,
    /// `AsyncWake`, `ReleaseObject`).
    pub fn drain_task_deferred(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &RegisteredThread,
        mut on_action: impl FnMut(DeferredAction),
    ) -> usize {
        let mut list = core::mem::replace(
            &mut self.task_private.get_mut(owner).deferred,
            DeferredList::new(),
        );
        self.drain_deferred_list(&mut list, thread, &mut on_action)
    }

    /// Drain an arbitrary caller-owned [`DeferredList`] with zero locks held.
    pub fn drain_deferred_list(
        &self,
        deferred: &mut DeferredList,
        thread: &RegisteredThread,
        mut on_action: impl FnMut(DeferredAction),
    ) -> usize {
        self.wait_table
            .drain_deferred(deferred, thread, |action| match action {
                DeferredAction::ReleaseSignalHandlers(sh) => {
                    self.teardown_signal_handlers(sh, thread, &mut on_action);
                }
                other => on_action(other),
            })
    }

    // =========================================================================
    // 3. Stop-the-World Coordination & Narrow Two-Kind Wait Interface (R4)
    // =========================================================================

    /// Broadcast a stop-the-world request across the [`QuiescenceDomain`] and
    /// immediately wake every task blocked in [`WaitKind::Interruptible`].
    ///
    /// Tasks blocked in [`WaitKind::Short`] are **not** aborted and will finish
    /// their short wait before parking at a safe point.
    pub fn request_stop_all(&self) {
        self.quiescence().request_park_all();
        self.waiters.wake_all_interruptible_for_stop();
        self.notify_stw_progress();
    }

    /// Clear a global stop-the-world request and wake all parked threads.
    pub fn unpark_all(&self) {
        self.quiescence().unpark_all();
    }

    /// Wait until every registered thread (excluding `caller`, if supplied) has
    /// parked at a safe point, up to `timeout`.
    ///
    /// Returns `false` if any thread (for example one in [`WaitKind::Short`])
    /// did not park before `timeout` elapsed.
    pub fn wait_all_parked(&self, caller: Option<&RegisteredThread>, timeout: Duration) -> bool {
        self.quiescence().wait_all_parked(caller, timeout)
    }

    /// Request a single task to stop (e.g. `ptrace` / targeted stop) and wake it
    /// if currently blocked in [`WaitKind::Interruptible`].
    pub fn request_task_stop(&self, task: Handle<Task>) {
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.state_flags
                .fetch_or(TASK_FLAG_STOP_REQUESTED, Ordering::AcqRel);
        }
        let _ = self.waiters.wake_stop_task(task);
    }

    /// Clear a per-task stop request flag.
    pub fn clear_task_stop(&self, task: Handle<Task>) {
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.state_flags
                .fetch_and(!TASK_FLAG_STOP_REQUESTED, Ordering::AcqRel);
        }
        self.notify_stw_progress();
    }

    /// Returns `true` if a per-task stop request is set on `task`.
    #[inline]
    pub fn is_task_stop_requested(&self, task: Handle<Task>) -> bool {
        self.task_atomics
            .get_guarded(&self.tasks, task)
            .is_some_and(|a| {
                (a.state_flags.load(Ordering::Acquire) & TASK_FLAG_STOP_REQUESTED) != 0
            })
    }

    /// Capture a [`WaitTicket`] before testing a condition or attaching to a
    /// [`WaitQueue`].
    #[inline]
    pub fn prepare_wait(&self, task: Handle<Task>) -> WaitTicket {
        self.waiters.prepare_wait(task)
    }

    /// Wake `task` explicitly (e.g. completion of a pager fetch for [`WaitKind::Short`]
    /// or an external readiness event).
    #[inline]
    pub fn wake_task(&self, task: Handle<Task>) -> bool {
        self.waiters.wake_event(task)
    }

    /// Block the calling task thread under the narrow two-kind wait interface.
    ///
    /// - Goes offline for quiescence via `RegisteredThread::go_offline()`
    ///   (panicking if any kernel lock guard is held!) while keeping
    ///   `PrivateOwner<Task>` (`OwnershipState::Running`).
    /// - [`WaitKind::Interruptible`]: returns early with
    ///   [`WaitResult::InterruptedByStop`] or [`WaitResult::InterruptedBySignal`].
    /// - [`WaitKind::Short`]: ignores stop-the-world requests and pending signals
    ///   until woken (or optional `deadline` expires).
    pub fn wait_with_ticket(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: WaitTicket,
        kind: WaitKind,
        deadline: Option<Deadline>,
    ) -> WaitResult {
        self.wait_inner(owner, thread, Some(ticket), kind, deadline)
    }

    /// Wait for `deadline` alone: no wake-up ends this wait, only what interrupts `kind`.
    /// Past the deadline it is the stop and signal check of [`Self::wait_with_ticket`].
    pub fn wait_for_deadline(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        kind: WaitKind,
        deadline: Deadline,
    ) -> WaitResult {
        self.wait_inner(owner, thread, None, kind, Some(deadline))
    }

    /// Wait while stopped (job-control or ptrace stop) until woken by an explicit
    /// event (`SIGCONT` ending the group stop, `PTRACE_CONT`, `PTRACE_DETACH`),
    /// a stop-the-world / task-stop request, `SIGKILL`, or thread-group exit
    /// (or an optional `deadline`).
    ///
    /// Unlike [`Self::wait_with_ticket`] with [`WaitKind::Interruptible`], ordinary
    /// catchable signals (including a pending caught, unblocked `SIGCONT`) and
    /// redundant `SIGSTOP` do **not** interrupt this wait. The caller can therefore
    /// leave the task's real `blocked_mask` untouched for the entire stop.
    pub fn wait_while_stopped_with_ticket(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: WaitTicket,
        deadline: Option<Deadline>,
    ) -> WaitResult {
        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("wait_while_stopped_with_ticket called on stale task");
        let tg = meta.thread_group;
        let domain = Arc::clone(thread.domain());

        self.off_cpu(task, || {
            self.waiters.block_wait(
                owner,
                thread,
                Some(ticket),
                WaitKind::Interruptible,
                deadline,
                &self.clock_rebase,
                || {
                    domain.is_park_requested()
                        || self.is_stw_active()
                        || self.is_task_stop_requested(task)
                },
                || {
                    self.pending_signals_for_handles(task, tg).contains(SIGKILL)
                        || self.is_group_exiting(tg)
                },
            )
        })
    }

    fn wait_inner(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: Option<WaitTicket>,
        kind: WaitKind,
        deadline: Option<Deadline>,
    ) -> WaitResult {
        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("wait_with_ticket called on stale task");
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let domain = Arc::clone(thread.domain());

        self.off_cpu(task, || {
            self.waiters.block_wait(
                owner,
                thread,
                ticket,
                kind,
                deadline,
                &self.clock_rebase,
                || {
                    domain.is_park_requested()
                        || self.is_stw_active()
                        || self.is_task_stop_requested(task)
                },
                || self.has_deliverable_signal_fast(task, tg, blocked) || self.is_group_exiting(tg),
            )
        })
    }

    /// Convenience helper: attach a `WakeKind::Task` entry to `queue`, wait
    /// until `is_ready()` returns `true` (or interrupted / timed out), and
    /// always detach the [`WaitEntry`] before returning.
    #[allow(clippy::too_many_arguments)]
    pub fn wait_on_queue(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        queue: Handle<WaitQueue>,
        interest_mask: u32,
        flags: u32,
        kind: WaitKind,
        deadline: Option<Deadline>,
        mut is_ready: impl FnMut() -> bool,
    ) -> Result<WaitResult, HostError> {
        let task = owner.handle();
        let entry =
            self.wait_table
                .attach(queue, WakeKind::Task { task }, interest_mask, flags, thread)?;

        let result = loop {
            let ticket = self.prepare_wait(task);
            if is_ready() {
                break WaitResult::Woken;
            }
            match self.wait_with_ticket(owner, thread, ticket, kind, deadline) {
                WaitResult::Woken => {
                    if is_ready() {
                        break WaitResult::Woken;
                    }
                }
                other => break other,
            }
        };

        let _ = self.wait_table.detach(queue, entry, thread);
        Ok(result)
    }

    /// Perform an absolute-deadline interruptible sleep on `deadline`, saving
    /// the absolute expiry in the task's [`RestartRecord`] before blocking.
    ///
    /// - If the task already has an armed deadline in its [`RestartRecord`]
    ///   (resuming after a transparent stop-the-world pause), pass `reuse_saved = true`
    ///   (or call [`Self::sleep_interruptible_resumable`]) so the original
    ///   absolute deadline is reused without drift.
    /// - On normal expiry (`remaining_nanos == 0`), clears the restart record
    ///   and returns [`SleepResult::Completed`].
    /// - On stop-the-world interruption, preserves the armed absolute deadline
    ///   in [`RestartRecord`] and returns [`SleepResult::InterruptedByStop`].
    /// - On signal interruption, computes exact `remaining_nanos` from
    ///   `deadline.expiry_nanos.saturating_sub(deadline.clock.now_nanos())` and
    ///   returns [`SleepResult::InterruptedBySignal`].
    pub fn sleep_interruptible(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        deadline: Deadline,
        syscall_nr: u64,
    ) -> SleepResult {
        self.sleep_interruptible_inner(owner, thread, deadline, syscall_nr, false)
    }

    /// Resumable variant of [`Self::sleep_interruptible`]: if the task's
    /// [`RestartRecord`] already carries an armed deadline (from a prior
    /// stop-the-world unwind), resumes against that exact stored absolute
    /// deadline instead of computing a new one from `fallback_clock` +
    /// `fallback_duration_nanos`.
    pub fn sleep_interruptible_resumable(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        fallback_clock: ClockId,
        fallback_duration_nanos: u64,
        syscall_nr: u64,
    ) -> SleepResult {
        let deadline = match self.task_restart.get(owner).deadline() {
            Some(existing) if self.task_restart.get(owner).is_active() => existing,
            _ => self
                .clock_rebase
                .deadline_after(fallback_clock, fallback_duration_nanos),
        };
        self.sleep_interruptible_inner(owner, thread, deadline, syscall_nr, true)
    }

    fn sleep_interruptible_inner(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        deadline: Deadline,
        syscall_nr: u64,
        preserve_existing_args: bool,
    ) -> SleepResult {
        // Persist absolute expiry in the task's RestartRecord BEFORE blocking.
        {
            let rec = self.task_restart.get_mut(owner);
            if !preserve_existing_args || !rec.is_active() {
                rec.arm(syscall_nr, RestartKind::RestartBlock, 0);
            } else {
                rec.flags |= RESTART_FLAG_ACTIVE;
            }
            rec.set_deadline(deadline);
        }

        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("sleep_interruptible called on stale task");
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let domain = Arc::clone(thread.domain());

        let outcome = self.off_cpu(task, || {
            self.waiters.block_wait(
                owner,
                thread,
                None,
                WaitKind::Interruptible,
                Some(deadline),
                &self.clock_rebase,
                || {
                    domain.is_park_requested()
                        || self.is_stw_active()
                        || self.is_task_stop_requested(task)
                },
                || self.has_deliverable_signal_fast(task, tg, blocked) || self.is_group_exiting(tg),
            )
        });

        match outcome {
            WaitResult::TimedOut | WaitResult::Woken => {
                self.task_restart.get_mut(owner).clear();
                SleepResult::Completed
            }
            WaitResult::InterruptedByStop => {
                let rec = self.task_restart.get_mut(owner);
                rec.restart_kind = RestartKind::StopTheWorld.to_u32();
                rec.set_bypass_seccomp(true);
                SleepResult::InterruptedByStop {
                    remaining_nanos: self.clock_rebase.remaining_nanos(deadline),
                }
            }
            WaitResult::InterruptedBySignal => SleepResult::InterruptedBySignal {
                remaining_nanos: self.clock_rebase.remaining_nanos(deadline),
            },
        }
    }

    // =========================================================================
    // 4. Signal Queues, Blocked Masks, and Shareable Handler Sets (R6 Task Half)
    // =========================================================================

    /// Read a task's current blocked signal mask.
    #[inline]
    pub fn blocked_mask(&self, owner: &PrivateOwner<Task>) -> SigSet {
        self.task_private.get(owner).blocked_sigset()
    }

    /// Set a task's blocked signal mask directly (always strips `SIGKILL`/`SIGSTOP`).
    /// A group signal that the task blocks from now on is offered to the group's other
    /// threads (Linux `retarget_shared_pending`).
    #[inline]
    pub fn set_blocked_mask(&self, owner: &mut PrivateOwner<Task>, mask: SigSet) {
        self.set_signal_masks(owner, mask, SigSet::EMPTY);
    }

    /// Enter `rt_sigtimedwait` for `set`: unblock it so that its signals wake the caller,
    /// and keep it held against senders. Returns the mask to give [`Self::end_sigwait`].
    pub fn begin_sigwait(&self, owner: &mut PrivateOwner<Task>, set: SigSet) -> SigSet {
        let old = self.blocked_mask(owner);
        self.set_signal_masks(owner, SigSet(old.0 & !set.0), set);
        old
    }

    /// Leave `rt_sigtimedwait`: block `old` again and hold nothing more.
    pub fn end_sigwait(&self, owner: &mut PrivateOwner<Task>, old: SigSet) {
        self.set_signal_masks(owner, old, SigSet::EMPTY);
    }

    fn set_signal_masks(&self, owner: &mut PrivateOwner<Task>, mask: SigSet, waited: SigSet) {
        let clean = mask.without_uncatchable();
        let st = self.task_private.get_mut(owner);
        let newly_blocked = clean.0 & !st.blocked_mask;
        st.blocked_mask = clean.0;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, owner.handle()) {
            // Held first: a signal blocked before a wait and waited for in it is in
            // `held_mask` before `blocked_mask` drops it, and stays there on the way out.
            a.held_mask
                .store(clean.0 | waited.without_uncatchable().0, Ordering::Release);
            a.blocked_mask.store(clean.0, Ordering::Release);
        }
        if newly_blocked != 0 {
            self.retarget_group_pending(owner.handle(), newly_blocked);
        }
    }

    /// `queue_group_signal` may have chosen `task` as the thread to take a signal from a
    /// mask it read before `task` blocked that signal. Wake the sleepers that still take it.
    fn retarget_group_pending(&self, task: Handle<Task>, newly_blocked: u64) {
        // Pairs with `queue_group_signal`: it publishes pending, fences, then reads masks.
        core::sync::atomic::fence(Ordering::SeqCst);
        let Some(tg) = self.task_tg_owner.owner_of(&self.tasks, task) else {
            return;
        };
        let pending = self
            .tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let stranded = pending & newly_blocked;
        if stranded == 0 {
            return;
        }
        if let Some(tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
            self.offer_group_pending(&tg_guard, task, stranded);
        }
    }

    /// Wake the group's other sleepers that take `stranded`, group signals `task` declines.
    pub(crate) fn offer_group_pending(
        &self,
        tg_guard: &RowWriteGuard<'_, ThreadGroup>,
        task: Handle<Task>,
        mut stranded: u64,
    ) {
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() && stranded != 0 {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            let takes = self
                .task_atomics
                .get_guarded(&self.tasks, cur)
                .map_or(0, |a| stranded & !a.blocked_mask.load(Ordering::Acquire));
            if cur != task && takes != 0 && self.waiters.wake_signal(cur) {
                stranded &= !takes;
            }
            cur = next;
        }
    }

    /// Implement Linux `rt_sigprocmask(how, set, oldset)` for the owning task.
    ///
    /// Always strips `SIGKILL` (9) and `SIGSTOP` (19) and returns the previous
    /// blocked mask.
    pub fn sigprocmask(
        &self,
        owner: &mut PrivateOwner<Task>,
        how: i32,
        set: Option<SigSet>,
    ) -> Result<SigSet, Errno> {
        let old = self.blocked_mask(owner);
        if let Some(new_set) = set {
            let updated = match how {
                SIG_BLOCK => old.union(new_set),
                SIG_UNBLOCK => old.difference(new_set),
                SIG_SETMASK => new_set,
                _ => return Err(Errno::EINVAL),
            };
            self.set_blocked_mask(owner, updated);
        }
        Ok(old)
    }

    /// Save the task's current blocked mask and temporarily replace it (for
    /// `rt_sigsuspend` / `ppoll` / `epoll_pwait`).
    pub fn enter_saved_sigmask(&self, owner: &mut PrivateOwner<Task>, temp_mask: SigSet) -> SigSet {
        let prev = self.blocked_mask(owner);
        {
            let st = self.task_private.get_mut(owner);
            st.saved_sigmask = prev.0;
            st.has_saved_sigmask = 1;
        }
        self.task_restart.get_mut(owner).set_saved_sigmask(prev);
        self.set_blocked_mask(owner, temp_mask);
        prev
    }

    /// Restore a previously saved signal mask (if active), clearing the saved flag.
    pub fn restore_saved_sigmask(&self, owner: &mut PrivateOwner<Task>) -> Option<SigSet> {
        let st = self.task_private.get_mut(owner);
        if st.has_saved_sigmask == 0 {
            return None;
        }
        let saved = SigSet(st.saved_sigmask).without_uncatchable();
        st.has_saved_sigmask = 0;
        st.saved_sigmask = 0;
        self.set_blocked_mask(owner, saved);
        Some(saved)
    }

    /// Query and/or update a task's alternate signal stack (`sigaltstack(2)`).
    ///
    /// Matches Linux descending-stack `on_sig_stack()` and `do_sigaltstack()` semantics:
    /// - `on_stack` holds iff `(ss_sp, ss_sp + ss_size]` contains `current_sp`
    ///   (`current_sp > ss_sp && current_sp - ss_sp <= ss_size`), matching descending stacks
    ///   on `arm64` and `x86_64`.
    /// - Rejects any modification while executing on the altstack with [`Errno::EPERM`].
    /// - Accepts `0`, `SS_DISABLE`, or `SS_ONSTACK` (ignored on input per POSIX/Linux,
    ///   acting as enable), rejecting `SS_DISABLE | SS_ONSTACK` and any unknown flag bits
    ///   with [`Errno::EINVAL`].
    /// - Rejects enabling a stack smaller than `MINSIGSTKSZ_ARM64` with [`Errno::ENOMEM`].
    pub fn sigaltstack(
        &self,
        owner: &mut PrivateOwner<Task>,
        new_ss: Option<SignalStack>,
        current_sp: u64,
    ) -> Result<SignalStack, Errno> {
        let cur = self.task_private.get(owner).signal_stack();
        let on_stack = (cur.flags & SS_DISABLE) == 0
            && cur.size > 0
            && current_sp > cur.sp
            && (current_sp - cur.sp) <= cur.size;

        let mut old = cur;
        if on_stack {
            old.flags |= SS_ONSTACK;
        }

        if let Some(ss) = new_ss {
            if on_stack {
                return Err(Errno::EPERM);
            }
            if ss.flags != 0 && ss.flags != SS_DISABLE && ss.flags != SS_ONSTACK {
                return Err(Errno::EINVAL);
            }
            let st = self.task_private.get_mut(owner);
            if ss.flags == SS_DISABLE {
                st.sigaltstack_sp = 0;
                st.sigaltstack_size = 0;
                st.sigaltstack_flags = SS_DISABLE;
            } else {
                if ss.size < MINSIGSTKSZ_ARM64 {
                    return Err(Errno::ENOMEM);
                }
                st.sigaltstack_sp = ss.sp;
                st.sigaltstack_size = ss.size;
                st.sigaltstack_flags = 0;
            }
        }

        Ok(old)
    }

    /// Query and/or install a signal action (`rt_sigaction(2)`) on `tg`.
    ///
    /// Strictly acquires `LockLevel::ThreadGroupSignal` -> `LockLevel::SignalHandlers`:
    /// - Rejects out-of-range signals (`!(1..=64)`) with [`Errno::EINVAL`].
    /// - Rejects any attempt to modify `SIGKILL` (9) or `SIGSTOP` (19) with
    ///   [`Errno::EINVAL`] (while allowing read-only queries `new_action = None`).
    /// - Strips `SIGKILL`/`SIGSTOP` from `new_action.mask`.
    /// - When setting a signal to `SIG_IGN` (or default-ignore `SIG_DFL`),
    ///   discards pending instances of that signal in `tg` (both group queue
    ///   and all tasks in `tg`).
    pub fn sigaction(
        &self,
        tg: Handle<ThreadGroup>,
        signo: i32,
        new_action: Option<KernelSigAction>,
        thread: &RegisteredThread,
    ) -> Result<KernelSigAction, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        if new_action.is_some() && is_uncatchable(signo) {
            return Err(Errno::EINVAL);
        }

        let mut discarded_items = Vec::new();
        let old = {
            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?;
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;

            if let Some(mut act) = new_action {
                act.mask = act.mask.without_uncatchable();
                let mut sh_guard = self
                    .sh_lock
                    .write(&self.signal_handlers, sh)
                    .ok_or(Errno::ESRCH)?;
                let table = sh_guard.write(&self.sh_actions);
                let prev = table.get(signo);
                table.set(signo, act);
                let ignored = is_disposition_ignored(signo, act);
                if let Some(ign) = self.sh_ignored.get_guarded(&self.signal_handlers, sh) {
                    let bit = SigSet::of(signo).0;
                    if ignored {
                        ign.fetch_or(bit, Ordering::Release);
                    } else {
                        ign.fetch_and(!bit, Ordering::Release);
                    }
                }
                drop(sh_guard);

                if ignored {
                    self.discard_signal_in_group_locked(
                        &mut tg_guard,
                        tg,
                        signo,
                        thread,
                        &mut discarded_items,
                    );
                    if signo == SIGCONT
                        && let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg)
                    {
                        a.stop_generation.fetch_add(1, Ordering::Relaxed);
                    }
                }
                prev
            } else {
                let sh_guard = self
                    .sh_lock
                    .read(&self.signal_handlers, sh)
                    .ok_or(Errno::ESRCH)?;
                sh_guard.read(&self.sh_actions).get(signo)
            }
        };

        for item in discarded_items {
            let _ = self.signal_items.free(thread, item);
        }

        Ok(old)
    }

    /// Return the current [`Handle<SignalHandlers>`] attached to `tg`.
    pub fn thread_group_signal_handlers(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<Handle<SignalHandlers>> {
        let tg_guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        Some(tg_guard.read(&self.tg_sig_state).signal_handlers)
    }

    /// The signal-handler table `task`'s thread group uses, read without a lock.
    pub fn task_signal_handlers(
        &self,
        thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Option<Handle<SignalHandlers>> {
        let tg = self.task_meta(thread, task)?.thread_group;
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map(|a| a.signal_handlers_hint.load(Ordering::Acquire))
    }

    /// Read the current reference count of a [`SignalHandlers`] row.
    pub fn signal_handlers_refcount(&self, sh: Handle<SignalHandlers>) -> Option<u32> {
        self.sh_refcount
            .get_guarded(&self.signal_handlers, sh)
            .map(|r| r.load(Ordering::Acquire))
    }

    /// Perform the `execve` signal-handler isolation step on `tg`:
    ///
    /// Allocates a fresh [`SignalHandlers`] row (`refcount = 1`), copies
    /// `SIG_IGN` dispositions while resetting all caught user handlers to
    /// `SIG_DFL`, atomically swaps `tg` onto the new row under
    /// `LockLevel::ThreadGroupSignal`, and decrements the previous handler
    /// set's refcount (deferring row free onto `deferred` if it reaches 0).
    pub fn execve_reset_signal_handlers(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<Handle<SignalHandlers>, HostError> {
        // Pre-allocate the fresh draft outside the thread-group lock.
        let mut sh_draft = self.signal_handlers.alloc_draft(thread)?;

        let (new_sh, old_sh) = {
            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .ok_or(HostError::NotFound)?;
            let old_sh = tg_guard.read(&self.tg_sig_state).signal_handlers;

            let reset_table = {
                let sh_guard = self
                    .sh_lock
                    .read(&self.signal_handlers, old_sh)
                    .ok_or(HostError::NotFound)?;
                sh_guard.read(&self.sh_actions).reset_for_execve()
            };

            let ignored_mask = reset_table.ignored_mask();
            self.sh_actions.init(&mut sh_draft, reset_table);
            self.sh_refcount
                .init(&sh_draft, |rc| rc.store(1, Ordering::Relaxed));
            self.sh_ignored
                .init(&sh_draft, |ign| ign.store(ignored_mask, Ordering::Relaxed));
            self.sh_signalfd_wq
                .init(&sh_draft, |wq| wq.store(Handle::INVALID, Ordering::Relaxed));
            let new_sh = sh_draft.publish();

            tg_guard.write(&self.tg_sig_state).signal_handlers = new_sh;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.signal_handlers_hint.store(new_sh, Ordering::Release);
            }
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                    a.ptrace_resume_sig.store(0, Ordering::Release);
                }
                cur = self
                    .task_tg_links
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
            (new_sh, old_sh)
        };

        if old_sh.is_valid() {
            self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred)?;
        }

        Ok(new_sh)
    }

    /// Queue a task-directed signal (`tkill` / `tgkill` / synchronous fault).
    ///
    /// - Standard signals (`1..=31`) coalesce if already pending in `task`'s
    ///   private queue (returns `Ok(false)` when coalesced or ignored).
    /// - Real-time signals (`32..=64`) are appended FIFO preserving `info`,
    ///   returning `Err(Errno::EAGAIN)` if the RT queue limit is reached.
    /// - Wakes `task` from an interruptible wait; the waiter goes back to sleep if it
    ///   blocks the signal.
    pub fn queue_task_signal(
        &self,
        task: Handle<Task>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        info.signo = signo;
        self.queue_task_signal_inner(task, info, None, thread)
    }

    /// Queue a forced synchronous fault signal (e.g. `SIGSEGV`, `SIGBUS`,
    /// `SIGILL`, `SIGFPE`) on the owning task.
    ///
    /// Matches Linux `force_sig_info_to_task`: if `signo` was ignored (`SIG_IGN`)
    /// or currently masked, resets its disposition to `SIG_DFL` and unblocks it
    /// so a faulting task can never ignore or spin forever on a fatal fault.
    pub fn force_task_signal(
        &self,
        owner: &mut PrivateOwner<Task>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let was_blocked = self.blocked_mask(owner).contains(signo);
        if was_blocked && !is_uncatchable(signo) {
            let unblocked = self.blocked_mask(owner).difference(SigSet::of(signo));
            self.set_blocked_mask(owner, unblocked);
        }
        info.signo = signo;
        self.queue_task_signal_inner(owner.handle(), info, Some(was_blocked), thread)
    }

    fn queue_task_signal_inner(
        &self,
        task: Handle<Task>,
        info: SigInfo,
        force_was_blocked: Option<bool>,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(info.signo) {
            return Err(Errno::EINVAL);
        }
        let tg = self
            .task_meta(thread, task)
            .ok_or(Errno::ESRCH)?
            .thread_group;
        self.send_signal(tg, Some(task), info, force_was_blocked, thread)
    }

    /// Queue a process-directed (thread-group-wide) signal (`kill` / `SIGTERM` /
    /// `SIGKILL`).
    ///
    /// - Standard signals (`1..=31`) coalesce if already pending in `tg`'s queue.
    /// - Real-time signals (`32..=64`) are appended FIFO preserving `info`,
    ///   bounded by `max_rt_pending` (`Err(Errno::EAGAIN)` when full).
    /// - Wakes an eligible task in `tg` whose blocked mask does not block `signo`
    ///   (and wakes **all** tasks in `tg` for `SIGKILL` / `SIGSTOP`).
    pub fn queue_group_signal(
        &self,
        tg: Handle<ThreadGroup>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        info.signo = signo;
        self.send_signal(tg, None, info, None, thread)
    }

    fn send_signal(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
        info: SigInfo,
        force_was_blocked: Option<bool>,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        let signo = info.signo;
        let item_draft = if is_rt_signal(signo) || !is_default_siginfo(&info) {
            self.signal_items.alloc_draft(thread).map(|mut draft| {
                self.si_info.init(&mut draft, QueuedSigInfo::from_abi(info));
                self.si_links.init(&mut draft, ListLinks::unlinked());
                Some(draft)
            })
        } else {
            Ok(None)
        };

        let mut discarded = Vec::new();
        let mut tg_guard = self.signal_guard(tg, task)?;
        // Linux `prepare_signal` drops signals once `SIGNAL_GROUP_EXIT` is set,
        // before running job-control preparation (so stop signals sent to an
        // already-exiting group do not flush pending `SIGCONT` or advance
        // `stop_generation`).
        if tg_guard.read(&self.tg_sig_state).exiting != 0 && signo != SIGKILL {
            return Ok(false);
        }
        let job_control = is_job_control_signal(signo);
        let mut discarded_since = false;
        if job_control
            && let Some(continue_epoch) =
                self.prepare_job_control_signal(&mut tg_guard, signo, thread, &mut discarded)
        {
            // This sender ended a stop: the parent learns of it before a thread can take the signal.
            let stops_before = self.stop_generation(tg);
            drop(tg_guard);
            for item in discarded.drain(..) {
                let _ = self.signal_items.free(thread, item);
            }
            self.report_group_continued(tg, continue_epoch, thread);
            #[cfg(test)]
            run_after_continue_report_hook();
            tg_guard = self.signal_guard(tg, task)?;
            // A stop signal generated, `sigaction` ignoring `SIGCONT`, or group exit
            // since the stop ended has discarded this `SIGCONT`.
            discarded_since = tg_guard.read(&self.tg_sig_state).exiting != 0
                || self.stop_generation(tg) != stops_before;
        }
        let target_sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
        let queued = if discarded_since {
            drop(tg_guard);
            Ok(false)
        } else {
            item_draft
                .map_err(|_| Errno::ENOMEM)
                .and_then(|draft| match task {
                    Some(task) => self.queue_task_signal_locked(
                        tg_guard,
                        task,
                        signo,
                        draft,
                        force_was_blocked,
                    ),
                    None => self.queue_group_signal_locked(tg_guard, signo, draft),
                })
        };
        for item in discarded {
            let _ = self.signal_items.free(thread, item);
        }
        if queued == Ok(true) {
            self.notify_signalfd_wq(target_sh, thread);
            self.notify_signalfd(tg, task, signo, thread);
        }
        queued
    }

    fn signal_guard(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
    ) -> Result<RowWriteGuard<'_, ThreadGroup>, Errno> {
        let tg_guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        if let Some(task) = task
            && self.task_tg_owner.owner_of(&self.tasks, task) != Some(tg)
        {
            return Err(Errno::ESRCH);
        }
        Ok(tg_guard)
    }

    fn stop_generation(&self, tg: Handle<ThreadGroup>) -> u64 {
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.stop_generation.load(Ordering::Relaxed))
    }

    fn queue_task_signal_locked(
        &self,
        mut tg_guard: RowWriteGuard<'_, ThreadGroup>,
        task: Handle<Task>,
        signo: i32,
        item_draft: Option<DraftSlot<'_, SignalQueueItem>>,
        force_was_blocked: Option<bool>,
    ) -> Result<bool, Errno> {
        let held = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(SigSet::EMPTY, |a| {
                SigSet(a.held_mask.load(Ordering::Acquire))
            });

        if let Some(was_blocked) = force_was_blocked
            && !is_uncatchable(signo)
        {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            if let Some(mut sh_guard) = self.sh_lock.write(&self.signal_handlers, sh) {
                let table = sh_guard.write(&self.sh_actions);
                let act = table.get(signo);
                if act.handler == SIG_IGN || was_blocked {
                    let dfl = KernelSigAction {
                        handler: SIG_DFL,
                        flags: 0,
                        restorer: 0,
                        mask: SigSet::EMPTY,
                    };
                    table.set(signo, dfl);
                    if let Some(ign) = self.sh_ignored.get_guarded(&self.signal_handlers, sh) {
                        let bit = SigSet::of(signo).0;
                        if is_disposition_ignored(signo, dfl) {
                            ign.fetch_or(bit, Ordering::Release);
                        } else {
                            ign.fetch_and(!bit, Ordering::Release);
                        }
                    }
                }
            }
        } else if force_was_blocked.is_none() && !is_uncatchable(signo) && !held.contains(signo) {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            let bit = SigSet::of(signo).0;
            if self
                .sh_ignored
                .get_guarded(&self.signal_handlers, sh)
                .is_some_and(|ign| (ign.load(Ordering::Acquire) & bit) != 0)
            {
                return Ok(false);
            }
        }

        let mut pending = *self
            .task_pending
            .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
            .map_err(|_| Errno::ESRCH)?;

        let bit = SigSet::of(signo).0;
        if signo == SIGSTOP
            && let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                &tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                task,
            )
            && (flags & TASK_STOP_SYNTH_SIGSTOP) != 0
        {
            // A real task-directed `SIGSTOP` promotes any synthetic fan-out bit so
            // a ptrace resume will not discard it.
            *self
                .task_stop_pending
                .write(&mut tg_guard, &self.task_tg_owner, &self.tasks, task) =
                flags & !TASK_STOP_SYNTH_SIGSTOP;
        }
        if is_std_signal(signo) {
            if (pending.pending_std & bit) != 0 {
                // Coalesce duplicate standard signal; optional draft auto-aborts on drop.
                return Ok(false);
            }
            if let Some(draft) = item_draft {
                let item = draft.publish();
                pending.items.push_back_container(
                    &mut tg_guard,
                    &self.si_owner,
                    &self.signal_items,
                    &self.si_links,
                    item,
                );
                pending.std_info_mask |= bit as u32;
            }
            pending.pending_std |= bit;
        } else {
            debug_assert!(is_rt_signal(signo));
            if pending.rt_count >= self.max_rt_pending() {
                return Err(Errno::EAGAIN);
            }
            let item = item_draft
                .expect("RT signals always allocate a queue item")
                .publish();
            pending.items.push_back_container(
                &mut tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                item,
            );
            pending.pending_rt |= bit;
            pending.rt_count += 1;
        }

        *self
            .task_pending
            .write(&mut tg_guard, &self.task_tg_owner, &self.tasks, task) = pending;

        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.pending_summary
                .store(pending.pending_mask().0, Ordering::Release);
        }

        // Not gated on the task's mask: a waiter can unblock `signo` before the store
        // above is visible to it and see nothing pending.
        let _ = self.waiters.wake_signal(task);

        Ok(true)
    }

    fn queue_group_signal_locked(
        &self,
        mut tg_guard: RowWriteGuard<'_, ThreadGroup>,
        signo: i32,
        item_draft: Option<DraftSlot<'_, SignalQueueItem>>,
    ) -> Result<bool, Errno> {
        let tg = tg_guard.handle();
        let tasks_head = tg_guard.read(&self.tg_tasks).head;

        // Check ignore disposition: on Linux, if handler is SIG_IGN (or default
        // ignore) and no task in the group masks the signal (e.g. for sigwait),
        // drop immediately without queuing or waking sleepers.
        if !is_uncatchable(signo) {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            let bit = SigSet::of(signo).0;
            let ignored = self
                .sh_ignored
                .get_guarded(&self.signal_handlers, sh)
                .is_some_and(|ign| (ign.load(Ordering::Acquire) & bit) != 0);
            if ignored {
                let mut any_blocks = false;
                let mut cur = tasks_head;
                while cur.is_valid() {
                    let next = self
                        .task_tg_links
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                        .map_or(Handle::INVALID, |l| l.next);
                    if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur)
                        && SigSet(a.held_mask.load(Ordering::Acquire)).contains(signo)
                    {
                        any_blocks = true;
                        break;
                    }
                    cur = next;
                }
                if !any_blocks {
                    return Ok(false);
                }
            }
        }

        let mut pending = tg_guard.read(&self.tg_sig_state).pending;
        let bit = SigSet::of(signo).0;
        if is_std_signal(signo) {
            if (pending.pending_std & bit) != 0 {
                return Ok(false);
            }
            if let Some(draft) = item_draft {
                let item = draft.publish();
                pending.items.push_back_container(
                    &mut tg_guard,
                    &self.si_owner,
                    &self.signal_items,
                    &self.si_links,
                    item,
                );
                pending.std_info_mask |= bit as u32;
            }
            pending.pending_std |= bit;
        } else {
            debug_assert!(is_rt_signal(signo));
            if pending.rt_count >= self.max_rt_pending() {
                return Err(Errno::EAGAIN);
            }
            let item = item_draft
                .expect("RT signals always allocate a queue item")
                .publish();
            pending.items.push_back_container(
                &mut tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                item,
            );
            pending.pending_rt |= bit;
            pending.rt_count += 1;
        }

        tg_guard.write(&self.tg_sig_state).pending = pending;
        if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
            a.pending_summary
                .store(pending.pending_mask().0, Ordering::Release);
        }

        // Dekker fence pairing with `TaskWaiter::block_on_waiter`'s
        // `in_interruptible_wait.store(true, Release); fence(SeqCst); load(pending_summary)`:
        // ensures our scan of `is_in_interruptible_wait(cur)` below cannot miss a
        // task entering an interruptible wait concurrently with `pending_summary.store`.
        core::sync::atomic::fence(Ordering::SeqCst);

        // Wake eligible task(s) in the thread group.
        let wake_all = is_uncatchable(signo);
        let mut fallback_target = Handle::INVALID;
        let mut woke_sleeping = false;
        let mut cur = tasks_head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            let eligible = wake_all
                || self
                    .task_atomics
                    .get_guarded(&self.tasks, cur)
                    .is_some_and(|a| {
                        !SigSet(a.blocked_mask.load(Ordering::Acquire))
                            .without_uncatchable()
                            .contains(signo)
                    });
            if eligible {
                if wake_all {
                    let _ = self.waiters.wake_signal(cur);
                } else if self.waiters.is_in_interruptible_wait(cur) {
                    let _ = self.waiters.wake_signal(cur);
                    woke_sleeping = true;
                    break;
                } else if !fallback_target.is_valid() {
                    fallback_target = cur;
                }
            }
            cur = next;
        }
        if !wake_all && !woke_sleeping && fallback_target.is_valid() {
            let _ = self.waiters.wake_signal(fallback_target);
        }

        Ok(true)
    }

    /// Linux `prepare_signal` for a job-control signal, on the guard that then queues it:
    /// discards the opposite pending signals of the group and of every thread. `SIGCONT`
    /// also ends a group stop and wakes every thread, returning `Some(continue_epoch)`
    /// so the caller reports the continue before queueing the signal (unless a stop
    /// signal, `sigaction` ignore of `SIGCONT`, or group exit intervened meanwhile).
    fn prepare_job_control_signal(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        signo: i32,
        thread: &RegisteredThread,
        discarded: &mut Vec<Handle<SignalQueueItem>>,
    ) -> Option<u64> {
        let tg = tg_guard.handle();
        if signo != SIGCONT {
            self.discard_signal_in_group_locked(tg_guard, tg, SIGCONT, thread, discarded);
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.stop_generation.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }
        for stop in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
            self.discard_signal_in_group_locked(tg_guard, tg, stop, thread, discarded);
        }
        if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
            a.stop_task.store(Handle::INVALID, Ordering::Release);
        }
        let st = tg_guard.write(&self.tg_sig_state);
        let continue_epoch = if st.stopped & GROUP_STOPPED != 0 {
            st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
            Some(st.stop_continue_epoch)
        } else {
            None
        };
        st.stopped = 0;
        st.stop_signal = 0;
        self.clear_group_stop_pending_locked(tg_guard, false);
        if continue_epoch.is_some() {
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                let _ = self.waiters.wake_event(cur);
                cur = self
                    .task_tg_links
                    .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
        }
        continue_epoch
    }

    /// Clear `task_stop_pending` on every thread in `tg_tasks` under `tg_signal_lock`.
    /// When `discard_synth_sigstop` is true, also remove any synthetic bare `SIGSTOP`
    /// queued by [`Self::stop_other_threads_locked`] while preserving real signals.
    pub(crate) fn clear_group_stop_pending_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        discard_synth_sigstop: bool,
    ) {
        let stop_bit = SigSet::of(SIGSTOP).0;
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                cur,
            ) && flags != 0
            {
                if discard_synth_sigstop
                    && (flags & TASK_STOP_SYNTH_SIGSTOP) != 0
                    && let Ok(&before) = self.task_pending.try_read_from_write(
                        tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        cur,
                    )
                    && (before.pending_std & stop_bit) != 0
                    && (before.std_info_mask & (stop_bit as u32)) == 0
                {
                    let mut queue = before;
                    queue.pending_std &= !stop_bit;
                    *self
                        .task_pending
                        .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = queue;
                    if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                        a.pending_summary
                            .store(queue.pending_mask().0, Ordering::Release);
                    }
                }
                *self
                    .task_stop_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = 0;
            }
            cur = next;
        }
    }

    /// `true` while `tg` is in a job-control stop.
    pub fn is_group_stopped(&self, tg: Handle<ThreadGroup>) -> bool {
        self.tg_signal_lock
            .read(&self.thread_groups, tg)
            .is_some_and(|g| (g.read(&self.tg_sig_state).stopped & GROUP_STOPPED) != 0)
    }

    /// The group stop has begun: mark every thread but `except` with
    /// `TASK_STOP_PENDING` (and `except` with `0`), queue a synthetic task-directed
    /// `SIGSTOP` on each sibling that does not already have one pending, and return
    /// the exact number of siblings marked (Linux `do_signal_stop`).
    pub(crate) fn stop_other_threads_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        except: Handle<Task>,
    ) -> u32 {
        let bit = SigSet::of(SIGSTOP).0;
        let mut marked = 0u32;
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if cur == except {
                *self
                    .task_stop_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = 0;
            } else {
                marked += 1;
                let mut flags = TASK_STOP_PENDING;
                if let Ok(&before) = self.task_pending.try_read_from_write(
                    tg_guard,
                    &self.task_tg_owner,
                    &self.tasks,
                    cur,
                ) && before.pending_std & bit == 0
                {
                    let mut queue = before;
                    queue.pending_std |= bit;
                    *self
                        .task_pending
                        .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = queue;
                    if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                        a.pending_summary
                            .store(queue.pending_mask().0, Ordering::Release);
                    }
                    flags |= TASK_STOP_SYNTH_SIGSTOP;
                    let _ = self.waiters.wake_signal(cur);
                }
                *self
                    .task_stop_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = flags;
            }
            cur = next;
        }
        marked
    }

    /// Lock-free fast check: returns `true` if `task` currently has any
    /// unblocked pending signal (either task-directed or group-directed).
    #[inline]
    pub fn has_deliverable_signal(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> bool {
        let task = owner.handle();
        let Some(meta) = self.task_meta(thread, task) else {
            return false;
        };
        let blocked = self.task_private.get(owner).blocked_sigset();
        self.has_deliverable_signal_fast(task, meta.thread_group, blocked)
    }

    #[inline]
    fn has_deliverable_signal_fast(
        &self,
        task: Handle<Task>,
        tg: Handle<ThreadGroup>,
        blocked: SigSet,
    ) -> bool {
        let eff_blocked = blocked.without_uncatchable().0;
        let task_pend = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let tg_pend = self
            .tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        ((task_pend | tg_pend) & !eff_blocked) != 0
    }

    /// Install an optional signal-queued observation hook.
    pub fn set_signalfd_notifier(&self, notifier: Weak<dyn SignalFdNotifier>) {
        *self.signalfd_notifier.write().unwrap() = Some(notifier);
        self.has_signalfd_notifier.store(true, Ordering::Release);
    }

    /// Install the epoll deferred-wake drainer (wired once by `rvisor-kernel-fs::Vfs`).
    pub fn set_epoll_wake_drainer(&self, drainer: Weak<dyn EpollWakeDrainer>) {
        *self.epoll_drainer.write().unwrap() = Some(drainer);
    }

    /// Return the per-[`SignalHandlers`] signalfd [`WaitQueue`] if one has been lazily allocated.
    #[inline]
    pub fn signalfd_wait_queue_if_present(
        &self,
        sh: Handle<SignalHandlers>,
    ) -> Option<Handle<WaitQueue>> {
        let wq = self
            .sh_signalfd_wq
            .get_guarded(&self.signal_handlers, sh)?
            .load(Ordering::Acquire);
        wq.is_valid().then_some(wq)
    }

    /// Sentinel stored in `sh_signalfd_wq` during [`Self::teardown_signal_handlers`].
    ///
    /// Live `WaitQueue` handles carry odd generations and unallocated cells hold
    /// [`Handle::INVALID`] (`generation == 0`), so an even non-zero generation
    /// (`!is_valid() && != Handle::INVALID`) permanently blocks a racing
    /// [`Self::ensure_signalfd_wait_queue`] from publishing a newly allocated queue
    /// onto a torn-down `SignalHandlers` row.
    const SIGNALFD_WQ_CLOSED: Handle<WaitQueue> = Handle::from_raw_parts(0, 2);

    /// Return the per-[`SignalHandlers`] signalfd [`WaitQueue`], lazily allocating it on first use.
    pub fn ensure_signalfd_wait_queue(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        let cell = self
            .sh_signalfd_wq
            .get_guarded(&self.signal_handlers, sh)
            .ok_or(HostError::NotFound)?;
        let existing = cell.load(Ordering::Acquire);
        if existing.is_valid() {
            return Ok(existing);
        }
        if existing == Self::SIGNALFD_WQ_CLOSED {
            return Err(HostError::NotFound);
        }
        let new_wq = self.wait_table.create_queue(thread)?;
        match cell.compare_exchange(Handle::INVALID, new_wq, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(new_wq),
            Err(winner) => {
                let _ = self.wait_table.destroy_queue(new_wq, thread);
                if winner.is_valid() {
                    Ok(winner)
                } else {
                    Err(HostError::NotFound)
                }
            }
        }
    }

    /// Return the per-[`SignalHandlers`] signalfd [`WaitQueue`] for `task`'s current
    /// signal-handler table, lazily allocating it on first use.
    pub fn ensure_task_signalfd_wait_queue(
        &self,
        task: Handle<Task>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        let sh = self
            .task_signal_handlers(thread, task)
            .ok_or(HostError::NotFound)?;
        self.ensure_signalfd_wait_queue(sh, thread)
    }

    #[inline]
    fn notify_signalfd_wq(&self, sh: Handle<SignalHandlers>, thread: &RegisteredThread) {
        let Some(wq) = self.signalfd_wait_queue_if_present(sh) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let _ = self
            .wait_table
            .notify(wq, EPOLLIN | EPOLLRDNORM, thread, &mut deferred);
        if !deferred.is_empty() {
            self.drain_epoll_deferred(thread, &mut deferred);
        }
    }

    fn drain_epoll_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList) {
        if deferred.is_empty() {
            return;
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "epoll deferred wakes must be drained with zero kernel locks held"
        );
        let drainer = self
            .epoll_drainer
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(d) = drainer {
            d.drain_deferred(thread, deferred);
        } else {
            let _ = self.wait_table.drain_deferred(deferred, thread, |_| {});
        }
    }

    #[inline]
    fn notify_signalfd(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
        signo: i32,
        thread: &RegisteredThread,
    ) {
        if !self.has_signalfd_notifier.load(Ordering::Acquire) {
            return;
        }
        let notifier = self
            .signalfd_notifier
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(n) = notifier {
            n.on_signal_queued(tg, task, signo, thread);
        }
    }

    /// Lock-free union of all pending signals for `(task, tg)` (used by `signalfd` `poll_readiness`).
    #[inline]
    pub fn pending_signals_for_handles(
        &self,
        task: Handle<Task>,
        tg: Handle<ThreadGroup>,
    ) -> SigSet {
        let task_pend = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let tg_pend = self
            .tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        SigSet(task_pend | tg_pend)
    }

    /// Read the union of all pending (including currently blocked) signals for
    /// `task` (`rt_sigpending(2)`).
    pub fn pending_signals(&self, owner: &PrivateOwner<Task>, thread: &RegisteredThread) -> SigSet {
        let task = owner.handle();
        let Some(meta) = self.task_meta(thread, task) else {
            return SigSet::EMPTY;
        };
        self.pending_signals_for_handles(task, meta.thread_group)
    }

    /// Dequeue the next unblocked deliverable signal for `owner`, resolving its
    /// [`KernelSigAction`] and [`SignalDisposition`] without race or deadlock
    /// across shared `CLONE_SIGHAND` handler sets.
    ///
    /// Strictly follows `LockLevel::ThreadGroupSignal` -> `LockLevel::SignalHandlers`:
    /// - Fast lock-free exit (`None`) when no unblocked signal is pending.
    /// - Prioritizes `SIGKILL`, then task-directed pending signals, then
    ///   group-directed pending signals (lowest signal number first; FIFO
    ///   within each RT signal number).
    /// - Discards signals whose current disposition is `SIG_IGN` (or default
    ///   `Ignore`) and loops to find the next deliverable signal.
    /// - Honors `SA_RESETHAND` atomically under `SignalHandlers` write lock.
    pub fn dequeue_deliverable_signal(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> Option<DeliveredSignal> {
        let task = owner.handle();
        let meta = self.task_meta(thread, task)?;
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();

        // Fast lock-free path when nothing deliverable is pending.
        if !self.has_deliverable_signal_fast(task, tg, blocked) {
            return None;
        }

        // Stack-backed fast path for freeing at most 1 item with zero heap allocation.
        let mut first_freed: Option<Handle<SignalQueueItem>> = None;
        let mut extra_freed: Vec<Handle<SignalQueueItem>> = Vec::new();
        let delivered = {
            let mut tg_guard = self.tg_signal_lock.write(&self.thread_groups, tg)?;

            loop {
                let (signo, info, from_group_queue, popped_item) =
                    match self.pop_next_signal_locked(&mut tg_guard, tg, task, blocked, thread) {
                        Some(found) => found,
                        None => break None,
                    };
                if let Some(item) = popped_item {
                    if first_freed.is_none() {
                        first_freed = Some(item);
                    } else {
                        extra_freed.push(item);
                    }
                }
                if signo == SIGSTOP
                    && !from_group_queue
                    && let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                        &tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        task,
                    )
                    && (flags & TASK_STOP_SYNTH_SIGSTOP) != 0
                {
                    *self.task_stop_pending.write(
                        &mut tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        task,
                    ) = flags & !TASK_STOP_SYNTH_SIGSTOP;
                }

                if let Some(resolved) = self.resolve_signal_disposition_locked(
                    &mut tg_guard,
                    signo,
                    info,
                    from_group_queue,
                ) {
                    break Some(resolved);
                }
            }
        };

        if let Some(item) = first_freed {
            let _ = self.signal_items.free(thread, item);
        }
        for item in extra_freed {
            let _ = self.signal_items.free(thread, item);
        }

        delivered
    }

    /// Resolve `signo`'s current disposition under `tg_signal_lock` (honoring
    /// `SA_RESETHAND` and setting `GROUP_STOP_DEQUEUED` for default stop signals).
    /// Returns `None` if `signo` is currently ignored (or default-ignored/continue).
    fn resolve_signal_disposition_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        signo: i32,
        info: SigInfo,
        from_group_queue: bool,
    ) -> Option<DeliveredSignal> {
        let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
        let mut action = if is_uncatchable(signo) {
            KernelSigAction {
                handler: SIG_DFL,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }
        } else {
            let sh_guard = self.sh_lock.read(&self.signal_handlers, sh)?;
            sh_guard.read(&self.sh_actions).get(signo)
        };

        if !is_uncatchable(signo)
            && action.handler != SIG_DFL
            && action.handler != SIG_IGN
            && (action.flags & SA_RESETHAND) != 0
        {
            let mut sh_wguard = self.sh_lock.write(&self.signal_handlers, sh)?;
            let table = sh_wguard.write(&self.sh_actions);
            action = table.get(signo);
            if action.handler != SIG_DFL
                && action.handler != SIG_IGN
                && (action.flags & SA_RESETHAND) != 0
            {
                let dfl = KernelSigAction {
                    handler: SIG_DFL,
                    flags: 0,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                };
                table.set(signo, dfl);
                if is_disposition_ignored(signo, dfl)
                    && let Some(ign) = self.sh_ignored.get_guarded(&self.signal_handlers, sh)
                {
                    ign.fetch_or(SigSet::of(signo).0, Ordering::Release);
                }
            }
        }

        if is_disposition_ignored(signo, action) {
            return None;
        }

        let disposition = if action.handler == SIG_DFL || is_uncatchable(signo) {
            SignalDisposition::Default(default_signal_action(signo))
        } else {
            SignalDisposition::Caught
        };
        if disposition == SignalDisposition::Default(DefaultSignalAction::Stop) {
            tg_guard.write(&self.tg_sig_state).stopped |= GROUP_STOP_DEQUEUED;
        }

        Some(DeliveredSignal {
            signo,
            info,
            action,
            disposition,
            from_group_queue,
        })
    }

    /// Lock-free read of any pending ptrace substitute signal recorded for `owner`
    /// by a tracer's `PTRACE_CONT` / `PTRACE_DETACH` (`0` when none).
    #[inline]
    pub fn ptrace_resume_sig(&self, owner: &PrivateOwner<Task>) -> i32 {
        self.task_atomics
            .get_guarded(&self.tasks, owner.handle())
            .map_or(0, |a| a.ptrace_resume_sig.load(Ordering::Acquire))
    }

    /// Clear any pending ptrace substitute signal recorded for `owner`.
    #[inline]
    pub fn clear_ptrace_resume_sig(&self, owner: &PrivateOwner<Task>) {
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, owner.handle()) {
            a.ptrace_resume_sig.store(0, Ordering::Release);
        }
    }

    /// Consume and resolve any pending ptrace substitute signal recorded for `owner`
    /// (Linux `ptrace_signal()` in `kernel/signal.c`):
    ///
    /// - If the substitute signal is blocked by `owner`'s `blocked_mask` (note
    ///   `SIGKILL` and `SIGSTOP` can never be blocked), requeue it onto `owner`'s
    ///   own thread-directed queue (`PIDTYPE_PID`) with all job-control generation
    ///   side effects (discarding opposite job-control signals and bumping
    ///   `stop_generation` for stop signals), and return `None`.
    /// - If unblocked, resolve its disposition directly without touching any
    ///   pending queue or job-control generation state, returning `Some(DeliveredSignal)`
    ///   for direct delivery (or `None` if ignored / default-continue).
    pub fn resolve_ptrace_substitute_signal(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> Option<DeliveredSignal> {
        let task = owner.handle();
        let sig = self
            .task_atomics
            .get_guarded(&self.tasks, task)?
            .ptrace_resume_sig
            .swap(0, Ordering::AcqRel);
        if sig == 0 || !is_valid_signal(sig) {
            return None;
        }
        let meta = self.task_meta(thread, task)?;
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let info = SigInfo {
            signo: sig,
            ..SigInfo::default()
        };
        if !is_uncatchable(sig) && blocked.contains(sig) {
            let _ = self.queue_task_signal(task, sig, info, thread);
            return None;
        }
        let mut tg_guard = self.tg_signal_lock.write(&self.thread_groups, tg)?;
        self.resolve_signal_disposition_locked(&mut tg_guard, sig, info, false)
    }

    /// Dequeue the lowest pending signal in `set` (task queue first, then the
    /// group queue) regardless of the blocked mask and disposition, for
    /// `rt_sigtimedwait(2)`. `SIGKILL`/`SIGSTOP` are never taken: a pending
    /// `SIGKILL` makes this return `None` so normal delivery terminates the group.
    pub fn dequeue_signal_in_set(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
        set: SigSet,
    ) -> Option<SigInfo> {
        let set = set.without_uncatchable();
        let pending = self.pending_signals(owner, thread);
        if pending.contains(SIGKILL) || (pending.0 & set.0) == 0 {
            return None;
        }
        let task = owner.handle();
        let tg = self.task_meta(thread, task)?.thread_group;
        let popped = {
            let mut tg_guard = self.tg_signal_lock.write(&self.thread_groups, tg)?;
            self.pop_next_signal_locked(&mut tg_guard, tg, task, SigSet(!set.0), thread)
        };
        let (signo, info, _, item) = popped?;
        if let Some(item) = item {
            let _ = self.signal_items.free(thread, item);
        }
        debug_assert!(set.contains(signo));
        Some(info)
    }

    /// Pop the highest-priority unblocked signal from either the task queue or
    /// the thread-group queue while holding `tg_signal_lock`.
    fn pop_next_signal_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        tg: Handle<ThreadGroup>,
        task: Handle<Task>,
        blocked: SigSet,
        thread: &RegisteredThread,
    ) -> Option<(i32, SigInfo, bool, Option<Handle<SignalQueueItem>>)> {
        let mut task_q = *self
            .task_pending
            .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, task)
            .ok()?;
        let mut group_q = tg_guard.read(&self.tg_sig_state).pending;

        let task_sig = task_q.next_deliverable_signo(blocked);
        let group_sig = group_q.next_deliverable_signo(blocked);

        // Prioritize SIGKILL from either queue, else task-directed queue before group queue.
        let (use_group, signo) = match (task_sig, group_sig) {
            (Some(SIGKILL), _) => (false, SIGKILL),
            (_, Some(SIGKILL)) => (true, SIGKILL),
            (Some(s), _) => (false, s),
            (None, Some(s)) => (true, s),
            (None, None) => return None,
        };

        if use_group {
            let (info, popped) =
                self.dequeue_signo_from_queue_locked(tg_guard, &mut group_q, signo, thread);
            tg_guard.write(&self.tg_sig_state).pending = group_q;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.pending_summary
                    .store(group_q.pending_mask().0, Ordering::Release);
            }
            Some((signo, info, true, popped))
        } else {
            let (info, popped) =
                self.dequeue_signo_from_queue_locked(tg_guard, &mut task_q, signo, thread);
            *self
                .task_pending
                .write(tg_guard, &self.task_tg_owner, &self.tasks, task) = task_q;
            if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
                a.pending_summary
                    .store(task_q.pending_mask().0, Ordering::Release);
            }
            Some((signo, info, false, popped))
        }
    }

    fn dequeue_signo_from_queue_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        queue: &mut PendingSignalQueue,
        signo: i32,
        thread: &RegisteredThread,
    ) -> (SigInfo, Option<Handle<SignalQueueItem>>) {
        let bit = SigSet::of(signo).0;
        let mut found_info = SigInfo {
            signo,
            ..SigInfo::default()
        };

        // Fast path: standard signal with default SigInfo (no SignalQueueItem allocated).
        if is_std_signal(signo) && (queue.std_info_mask & (bit as u32)) == 0 {
            queue.pending_std &= !bit;
            return (found_info, None);
        }

        let mut target_item = Handle::INVALID;
        let mut another_same_rt = false;
        {
            let pin = thread.pin();
            let mut cur = queue.items.head;
            while cur.is_valid() {
                let next = self
                    .si_links
                    .try_read_from_write(tg_guard, &self.si_owner, &self.signal_items, cur)
                    .map_or(Handle::INVALID, |l| l.next);
                if let Some(qinfo) = self.si_info.get(&pin, &self.signal_items, cur)
                    && qinfo.signo == signo
                {
                    if !target_item.is_valid() {
                        target_item = cur;
                        found_info = qinfo.to_abi();
                        if is_std_signal(signo) {
                            break;
                        }
                    } else {
                        another_same_rt = true;
                        break;
                    }
                }
                cur = next;
            }
        }

        let popped = if target_item.is_valid() {
            queue.items.remove_container(
                tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                target_item,
            );
            Some(target_item)
        } else {
            None
        };

        if is_std_signal(signo) {
            queue.pending_std &= !bit;
            queue.std_info_mask &= !(bit as u32);
        } else {
            queue.rt_count = queue.rt_count.saturating_sub(1);
            if !another_same_rt {
                queue.pending_rt &= !bit;
            }
        }

        (found_info, popped)
    }

    fn discard_signal_in_group_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        tg: Handle<ThreadGroup>,
        signo: i32,
        thread: &RegisteredThread,
        discarded_items: &mut Vec<Handle<SignalQueueItem>>,
    ) {
        let bit = SigSet::of(signo).0;
        // 1. Group queue.
        let mut group_q = tg_guard.read(&self.tg_sig_state).pending;
        if (group_q.pending_mask().0 & bit) != 0 {
            self.remove_all_signo_locked(tg_guard, &mut group_q, signo, thread, discarded_items);
            tg_guard.write(&self.tg_sig_state).pending = group_q;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.pending_summary
                    .store(group_q.pending_mask().0, Ordering::Release);
            }
        }

        // 2. Every task's private queue in this thread group.
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(mut task_q) = self
                .task_pending
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .copied()
                && (task_q.pending_mask().0 & bit) != 0
            {
                self.remove_all_signo_locked(tg_guard, &mut task_q, signo, thread, discarded_items);
                *self
                    .task_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = task_q;
                if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                    a.pending_summary
                        .store(task_q.pending_mask().0, Ordering::Release);
                }
            }
            cur = next;
        }
    }

    fn remove_all_signo_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        queue: &mut PendingSignalQueue,
        signo: i32,
        thread: &RegisteredThread,
        discarded_items: &mut Vec<Handle<SignalQueueItem>>,
    ) {
        let bit = SigSet::of(signo).0;
        if is_std_signal(signo) && (queue.std_info_mask & (bit as u32)) == 0 {
            queue.pending_std &= !bit;
            return;
        }

        let mut to_remove = Vec::new();
        {
            let pin = thread.pin();
            let mut cur = queue.items.head;
            while cur.is_valid() {
                let next = self
                    .si_links
                    .try_read_from_write(tg_guard, &self.si_owner, &self.signal_items, cur)
                    .map_or(Handle::INVALID, |l| l.next);
                if let Some(qinfo) = self.si_info.get(&pin, &self.signal_items, cur)
                    && qinfo.signo == signo
                {
                    to_remove.push(cur);
                }
                cur = next;
            }
        }

        let is_rt = is_rt_signal(signo);
        for item in to_remove {
            queue.items.remove_container(
                tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                item,
            );
            if is_rt {
                queue.rt_count = queue.rt_count.saturating_sub(1);
            }
            discarded_items.push(item);
        }

        if is_std_signal(signo) {
            queue.pending_std &= !bit;
            queue.std_info_mask &= !(bit as u32);
        } else {
            queue.pending_rt &= !bit;
        }
    }

    /// Return whether group exit has been initiated on `tg` and its exit status.
    pub fn thread_group_exit_status(&self, tg: Handle<ThreadGroup>) -> Option<(bool, i32)> {
        let guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        let st = guard.read(&self.tg_sig_state);
        Some((st.exiting != 0, st.exit_status))
    }

    /// Lock-free check whether `tg` has initiated group exit.
    #[inline]
    pub fn is_group_exiting(&self, tg: Handle<ThreadGroup>) -> bool {
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .is_some_and(|a| a.group_exiting.load(Ordering::Acquire) != 0)
    }

    /// Lock-free count of currently live tasks in `tg`.
    #[inline]
    pub fn thread_group_live_tasks(&self, tg: Handle<ThreadGroup>) -> Option<u32> {
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map(|a| a.live_tasks.load(Ordering::Acquire))
    }

    /// Read the parent `ThreadGroup` and child count under `LockLevel::ProcessTree`.
    pub fn thread_group_tree_info(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<(Handle<ThreadGroup>, u32)> {
        let pt_guard = self.process_tree_lock.read();
        let links = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)?;
        Some((links.parent, links.children.len()))
    }

    // =========================================================================
    // 5. SignalHandlers Refcounting Helpers & Snapshot Flush
    // =========================================================================

    pub(crate) fn alloc_signal_handlers(
        &self,
        actions: SignalActionTable,
        thread: &RegisteredThread,
    ) -> Result<Handle<SignalHandlers>, HostError> {
        let ignored_mask = actions.ignored_mask();
        let mut draft = self.signal_handlers.alloc_draft(thread)?;
        self.sh_actions.init(&mut draft, actions);
        self.sh_refcount
            .init(&draft, |rc| rc.store(1, Ordering::Relaxed));
        self.sh_ignored
            .init(&draft, |ign| ign.store(ignored_mask, Ordering::Relaxed));
        self.sh_signalfd_wq
            .init(&draft, |wq| wq.store(Handle::INVALID, Ordering::Relaxed));
        Ok(draft.publish())
    }

    pub(crate) fn inc_signal_handlers_ref(&self, sh: Handle<SignalHandlers>) -> Option<u32> {
        let rc = self.sh_refcount.get_guarded(&self.signal_handlers, sh)?;
        let prev = rc.fetch_add(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "inc_signal_handlers_ref on zero refcount");
        Some(prev + 1)
    }

    fn teardown_signal_handlers(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
        on_action: &mut impl FnMut(DeferredAction),
    ) {
        let wq = self
            .sh_signalfd_wq
            .get_guarded(&self.signal_handlers, sh)
            .map_or(Handle::INVALID, |cell| {
                cell.swap(Self::SIGNALFD_WQ_CLOSED, Ordering::AcqRel)
            });
        if wq.is_valid() {
            let mut wake_def = DeferredList::new();
            // Linux `wake_up_pollfree` (`EPOLLHUP | POLLFREE`): `EPOLLHUP`
            // unconditionally matches every epoll interest and wakes all task
            // sleepers before the queue is destroyed.
            let _ = self.wait_table.notify(wq, EPOLLHUP, thread, &mut wake_def);
            let _ = self.wait_table.destroy_queue(wq, thread);
            if !wake_def.is_empty() {
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "signalfd pollfree wakes must be drained with zero kernel locks held"
                );
                let drainer = self
                    .epoll_drainer
                    .read()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade);
                if let Some(d) = drainer {
                    d.drain_deferred(thread, &mut wake_def);
                } else {
                    let _ = self
                        .wait_table
                        .drain_deferred(&mut wake_def, thread, on_action);
                }
            }
        }
        let _ = self.signal_handlers.free(thread, sh);
    }

    pub(crate) fn release_signal_handlers_direct(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
    ) {
        if let Some(rc) = self.sh_refcount.get_guarded(&self.signal_handlers, sh) {
            let prev = rc.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(prev > 0, "SignalHandlers refcount underflow");
            if prev == 1 {
                self.teardown_signal_handlers(sh, thread, &mut |_| {});
            }
        }
    }

    /// Decrement `SignalHandlers` refcount; if it reaches 0, push
    /// `DeferredItem::release_signal_handlers` onto `deferred` (never freeing
    /// under a lock).
    pub fn dec_signal_handlers_ref_deferred(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<bool, HostError> {
        let Some(rc) = self.sh_refcount.get_guarded(&self.signal_handlers, sh) else {
            return Ok(false);
        };
        let prev = rc.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "SignalHandlers refcount underflow");
        if prev == 1 {
            deferred.push(
                &self.deferred_pool,
                thread,
                DeferredItem::release_signal_handlers(sh),
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Flush all tables' per-thread magazines and limbo lists for snapshot safe points.
    pub fn flush_for_snapshot(&self, thread: &mut RegisteredThread) {
        self.tasks.flush_for_snapshot(thread);
        self.thread_groups.flush_for_snapshot(thread);
        self.signal_handlers.flush_for_snapshot(thread);
        self.signal_items.flush_for_snapshot(thread);
        self.wait_table.flush_for_snapshot(thread);
        self.futex_table.flush_for_snapshot(thread);
    }
}

#[cfg(test)]
std::thread_local! {
    static AFTER_CONTINUE_REPORT_HOOK: core::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        core::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_after_continue_report_hook() {
    let hook = AFTER_CONTINUE_REPORT_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_abi::signal::{
        KernelSigAction, SA_ONSTACK, SA_RESTORER, SA_SIGINFO, SIG_BLOCK, SIG_IGN, SIGPIPE, SIGTERM,
        SIGUSR1, SIGUSR2, SS_DISABLE, SS_ONSTACK, SigInfo, SigSet, SignalStack,
    };
    use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, with_scoped_host};
    use rvisor_kernel_table::{Handle, QuiescenceDomain};

    use super::{TaskHandleSet, TaskTables};
    use crate::process::ForkOptions;
    use crate::resources::{RLIMIT_NOFILE, RLimit};
    use crate::signal::{MINSIGSTKSZ_ARM64, SignalActionTable};

    #[repr(C, align(4096))]
    struct TestPage([AtomicU8; 4096]);

    struct ScopedUnitHost {
        next_id: AtomicU64,
        regions: Mutex<HashMap<RegionId, Arc<Vec<TestPage>>>>,
    }

    impl ScopedUnitHost {
        fn new() -> Self {
            Self {
                next_id: AtomicU64::new(1),
                regions: Mutex::new(HashMap::new()),
            }
        }
    }

    impl Host for ScopedUnitHost {
        fn page_size(&self) -> usize {
            4096
        }
        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let pages = len.div_ceil(4096);
            let mut vec = Vec::with_capacity(pages);
            for _ in 0..pages {
                vec.push(TestPage([const { AtomicU8::new(0) }; 4096]));
            }
            let arc = Arc::new(vec);
            let base = arc.as_ptr().expose_provenance();
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
            self.regions.lock().unwrap().insert(id, arc);
            Ok(HostRegion {
                id,
                base,
                len: pages * 4096,
            })
        }
        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }
        fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions.lock().unwrap().remove(&region);
            Ok(())
        }
        fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
            Ok(())
        }
        fn dirty_pages(
            &self,
            _: RegionId,
            _: usize,
            _: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            bitmap_out.fill(0);
            Ok(0)
        }
        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0x5A);
            Ok(())
        }
        fn monotonic_nanos(&self) -> u64 {
            1_000
        }
        fn boottime_nanos(&self) -> u64 {
            1_000
        }
        fn realtime_nanos(&self) -> u64 {
            1_000
        }
        fn write_console(&self, _: &[u8]) {}
    }

    #[test]
    fn sigaltstack_linux_boundaries_and_ss_onstack_input() {
        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
            let spawned = tasks
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let mut owner = spawned.owner;

            let ss_sp = 0x5000_0000u64;
            let ss_size = MINSIGSTKSZ_ARM64 * 2;
            let ss_top = ss_sp + ss_size;

            // 1. Input `SS_ONSTACK` is accepted (ignored on input per Linux/POSIX) and enables the stack.
            let old = tasks
                .sigaltstack(
                    &mut owner,
                    Some(SignalStack {
                        sp: ss_sp,
                        flags: SS_ONSTACK,
                        _pad: 0,
                        size: ss_size,
                    }),
                    0x7000_0000,
                )
                .unwrap();
            assert_eq!(old.flags, SS_DISABLE);

            // Stored flags must NOT persist SS_ONSTACK when queried off-stack.
            let off_q = tasks.sigaltstack(&mut owner, None, 0x7000_0000).unwrap();
            assert_eq!(off_q.sp, ss_sp);
            assert_eq!(off_q.size, ss_size);
            assert_eq!(off_q.flags, 0);

            // 2. Descending-stack half-open boundary `(ss_sp, ss_sp + ss_size]`:
            //    - `sp == ss_sp` is NOT on stack.
            let at_base = tasks.sigaltstack(&mut owner, None, ss_sp).unwrap();
            assert_eq!(at_base.flags & SS_ONSTACK, 0, "sp == ss_sp is not on stack");

            //    - `sp == ss_sp + 1` IS on stack.
            let above_base = tasks.sigaltstack(&mut owner, None, ss_sp + 1).unwrap();
            assert_eq!(above_base.flags & SS_ONSTACK, SS_ONSTACK);

            //    - `sp == ss_sp + ss_size` IS on stack (initial top of descending stack).
            let at_top = tasks.sigaltstack(&mut owner, None, ss_top).unwrap();
            assert_eq!(
                at_top.flags & SS_ONSTACK,
                SS_ONSTACK,
                "sp == ss_sp + ss_size must report SS_ONSTACK"
            );

            //    - `sp == ss_sp + ss_size + 1` is NOT on stack.
            let past_top = tasks.sigaltstack(&mut owner, None, ss_top + 1).unwrap();
            assert_eq!(past_top.flags & SS_ONSTACK, 0);

            // 3. Modifying (including `SS_DISABLE`) while at `sp == ss_sp + ss_size` fails with EPERM.
            assert_eq!(
                tasks.sigaltstack(
                    &mut owner,
                    Some(SignalStack {
                        sp: 0,
                        flags: SS_DISABLE,
                        _pad: 0,
                        size: 0,
                    }),
                    ss_top,
                ),
                Err(Errno::EPERM)
            );

            // 4. `SS_DISABLE | SS_ONSTACK` is invalid (`EINVAL`); undersized `SS_ONSTACK` -> `ENOMEM`.
            assert_eq!(
                tasks.sigaltstack(
                    &mut owner,
                    Some(SignalStack {
                        sp: ss_sp,
                        flags: SS_DISABLE | SS_ONSTACK,
                        _pad: 0,
                        size: ss_size,
                    }),
                    ss_sp,
                ),
                Err(Errno::EINVAL)
            );
            assert_eq!(
                tasks.sigaltstack(
                    &mut owner,
                    Some(SignalStack {
                        sp: ss_sp,
                        flags: SS_ONSTACK,
                        _pad: 0,
                        size: MINSIGSTKSZ_ARM64 - 1,
                    }),
                    ss_sp,
                ),
                Err(Errno::ENOMEM)
            );

            // 5. Disabling at `sp == ss_sp` (off-stack boundary) succeeds.
            let prev = tasks
                .sigaltstack(
                    &mut owner,
                    Some(SignalStack {
                        sp: 0,
                        flags: SS_DISABLE,
                        _pad: 0,
                        size: 0,
                    }),
                    ss_sp,
                )
                .unwrap();
            assert_eq!(prev.flags, 0);
            let after_disable = tasks.sigaltstack(&mut owner, None, ss_top).unwrap();
            assert_eq!(after_disable.flags, SS_DISABLE);
        });
    }

    #[test]
    fn process_snapshot_state_round_trips_and_refuses_what_it_cannot_describe() {
        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
            let init = tasks
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let mut owner = init.owner;
            let tg = init.thread_group;

            let term = KernelSigAction {
                handler: 0x40_1000,
                flags: SA_RESTORER | SA_ONSTACK | SA_SIGINFO,
                restorer: 0x40_2000,
                mask: SigSet::of(SIGUSR1),
            };
            tasks.sigaction(tg, SIGTERM, Some(term), &thread).unwrap();
            let ignore = KernelSigAction {
                handler: SIG_IGN,
                ..KernelSigAction::default()
            };
            tasks.sigaction(tg, SIGPIPE, Some(ignore), &thread).unwrap();

            let blocked = SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0 | SigSet::of(40).0);
            tasks
                .sigprocmask(&mut owner, SIG_BLOCK, Some(blocked))
                .unwrap();
            tasks
                .queue_task_signal(init.task, SIGUSR1, SigInfo::default(), &thread)
                .unwrap();
            let payload = |byte: u8| SigInfo {
                code: -1,
                fields: [byte; 112],
                ..SigInfo::default()
            };
            tasks
                .queue_group_signal(tg, SIGUSR2, payload(1), &thread)
                .unwrap();
            tasks
                .queue_group_signal(tg, 40, payload(2), &thread)
                .unwrap();
            tasks
                .queue_group_signal(tg, 40, payload(3), &thread)
                .unwrap();
            let nofile = RLimit { cur: 77, max: 99 };
            tasks.set_rlimit(tg, RLIMIT_NOFILE, nofile).unwrap();
            tasks.set_dumpable(tg, 0).unwrap();
            tasks.set_comm(init.task, b"snapshotted");
            tasks.set_pdeathsig(init.task, SIGUSR1).unwrap();
            tasks.set_child_subreaper(tg, true).unwrap();

            let state = tasks
                .capture_process_snapshot_state(&thread, init.task)
                .unwrap();
            assert_eq!(state.actions.len(), 2);
            assert_eq!(state.task_pending.len(), 1);
            assert_eq!(state.group_pending.len(), 3);

            let restored = TaskTables::new(Arc::clone(&domain)).unwrap();
            let init2 = restored
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let mut owner2 = init2.owner;
            restored.set_blocked_mask(&mut owner2, blocked);
            restored
                .restore_process_snapshot_state(&owner2, &thread, &state)
                .unwrap();
            assert_eq!(
                restored.capture_process_snapshot_state(&thread, init2.task),
                Ok(state.clone())
            );

            let tg2 = init2.thread_group;
            assert_eq!(restored.sigaction(tg2, SIGTERM, None, &thread), Ok(term));
            assert_eq!(restored.rlimit(tg2, RLIMIT_NOFILE), Ok(nofile));
            assert_eq!(&restored.comm(init2.task)[..12], b"snapshotted\0");
            assert_eq!(restored.pending_signals(&owner2, &thread), blocked);
            assert!(!restored.has_deliverable_signal(&owner2, &thread));

            restored.set_blocked_mask(&mut owner2, SigSet::EMPTY);
            let mut delivered = Vec::new();
            while let Some(sig) = restored.dequeue_deliverable_signal(&owner2, &thread) {
                delivered.push((sig.signo, sig.info.fields[0], sig.from_group_queue));
            }
            assert_eq!(
                delivered,
                [
                    (SIGUSR1, 0, false),
                    (SIGUSR2, 1, true),
                    (40, 2, true),
                    (40, 3, true)
                ]
            );

            let corrupt = |f: fn(&mut crate::snapshot::ProcessSnapshotState)| {
                let mut bad = state.clone();
                f(&mut bad);
                restored.restore_process_snapshot_state(&owner2, &thread, &bad)
            };
            assert_eq!(
                corrupt(|s| s.limits[RLIMIT_NOFILE as usize].cur = 100),
                Err(Errno::EINVAL)
            );
            assert_eq!(
                corrupt(|s| s.limits[RLIMIT_NOFILE as usize].max = u64::MAX),
                Err(Errno::EINVAL)
            );
            assert_eq!(corrupt(|s| s.dumpable = 3), Err(Errno::EINVAL));
            assert_eq!(corrupt(|s| s.next_tid = u32::MAX), Err(Errno::EINVAL));

            let child = tasks
                .fork_process(&owner, ForkOptions::default(), &thread)
                .unwrap();
            tasks.exit_task(child.owner, 0, &thread);
            assert_eq!(
                tasks.capture_process_snapshot_state(&thread, init.task),
                Err("the process has child processes it has not reaped")
            );
        });
    }

    #[test]
    fn signalfd_wq_teardown_tombstone_prevents_concurrent_alloc_leak() {
        assert!(!TaskTables::SIGNALFD_WQ_CLOSED.is_valid());
        assert_ne!(TaskTables::SIGNALFD_WQ_CLOSED, Handle::INVALID);

        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        let host = HOST.get_or_init(ScopedUnitHost::new);
        with_scoped_host(host, || {
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
            let baseline_queues = tasks.wait_table().queues_table().stats().live_rows;

            // Deterministic check: once `teardown_signal_handlers` swaps the cell, a
            // concurrent caller holding the cell (or re-entering before row reclamation)
            // observes `SIGNALFD_WQ_CLOSED`, fails its `Handle::INVALID` CAS, and
            // cannot publish a leaked `WaitQueue`.
            let sh = tasks
                .alloc_signal_handlers(SignalActionTable::default(), &thread)
                .unwrap();
            let cell = tasks
                .sh_signalfd_wq
                .get_guarded(&tasks.signal_handlers, sh)
                .expect("fresh SignalHandlers cell");
            tasks.teardown_signal_handlers(sh, &thread, &mut |_| {});
            assert_eq!(cell.load(Ordering::Acquire), TaskTables::SIGNALFD_WQ_CLOSED);
            let leaked_wq = tasks.wait_table().create_queue(&thread).unwrap();
            assert_eq!(
                cell.compare_exchange(
                    Handle::INVALID,
                    leaked_wq,
                    Ordering::AcqRel,
                    Ordering::Acquire
                ),
                Err(TaskTables::SIGNALFD_WQ_CLOSED)
            );
            assert!(tasks.wait_table().destroy_queue(leaked_wq, &thread));
            assert_eq!(
                tasks.ensure_signalfd_wait_queue(sh, &thread),
                Err(HostError::NotFound)
            );
            assert_eq!(
                tasks.wait_table().queues_table().stats().live_rows,
                baseline_queues
            );

            // Multi-threaded race: hammer `ensure_signalfd_wait_queue` concurrently with
            // `teardown_signal_handlers` across many rows and verify zero leaked queues.
            for _ in 0..200 {
                let sh = tasks
                    .alloc_signal_handlers(SignalActionTable::default(), &thread)
                    .unwrap();
                let barrier = std::sync::Barrier::new(2);
                std::thread::scope(|s| {
                    let tasks_ref = &tasks;
                    let domain_ref = &domain;
                    let barrier_ref = &barrier;
                    s.spawn(move || {
                        with_scoped_host(host, || {
                            let t2 = domain_ref.register();
                            barrier_ref.wait();
                            let _ = tasks_ref.ensure_signalfd_wait_queue(sh, &t2);
                        });
                    });
                    barrier.wait();
                    tasks.teardown_signal_handlers(sh, &thread, &mut |_| {});
                });
            }
            assert_eq!(
                tasks.wait_table().queues_table().stats().live_rows,
                baseline_queues,
                "concurrent ensure_signalfd_wait_queue vs teardown must never leak a WaitQueue"
            );
        });
    }

    #[test]
    fn sigcont_sig_ign_during_continue_report_discards_in_flight_sigcont() {
        use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP};
        use rvisor_kernel_table::held_lock_count;

        use crate::process::GroupStop;

        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        let host = HOST.get_or_init(ScopedUnitHost::new);
        with_scoped_host(host, || {
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
            let init = tasks
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let mut child = tasks
                .fork_process(&init.owner, ForkOptions::default(), &thread)
                .unwrap();
            let child_tg = child.thread_group;

            // Install a caught SIGCONT handler and block SIGCONT on the child so that
            // even after SIG_IGN is installed, `queue_group_signal_locked` would still
            // queue SIGCONT (for `sigwait`) unless `discarded_since` caught the flush.
            let caught = KernelSigAction {
                handler: 0x40_1000,
                ..KernelSigAction::default()
            };
            tasks
                .sigaction(child_tg, SIGCONT, Some(caught), &thread)
                .unwrap();
            tasks
                .sigprocmask(&mut child.owner, SIG_BLOCK, Some(SigSet::of(SIGCONT)))
                .unwrap();

            assert_eq!(
                tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
                GroupStop::Started
            );
            assert!(tasks.is_group_stopped(child_tg));

            // Hold right after `report_group_continued` and install `SIG_IGN` for `SIGCONT`
            // from a second thread before the sender re-acquires `tg_guard`.
            let tasks_clone = Arc::clone(&tasks);
            let domain_clone = Arc::clone(&domain);
            super::AFTER_CONTINUE_REPORT_HOOK.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    std::thread::scope(|s| {
                        s.spawn(move || {
                            with_scoped_host(host, || {
                                let t2 = domain_clone.register();
                                let ign = KernelSigAction {
                                    handler: SIG_IGN,
                                    ..KernelSigAction::default()
                                };
                                tasks_clone
                                    .sigaction(child_tg, SIGCONT, Some(ign), &t2)
                                    .unwrap();
                            });
                        });
                    });
                }));
            });

            let queued = tasks
                .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread)
                .unwrap();
            assert!(
                !queued,
                "in-flight SIGCONT must be discarded when sigaction installs SIG_IGN between report and queue"
            );
            assert!(!tasks.is_group_stopped(child_tg));
            assert!(
                !tasks
                    .pending_signals(&child.owner, &thread)
                    .contains(SIGCONT),
                "SIGCONT must not be left pending after sigaction(SIGCONT, SIG_IGN)"
            );
            assert_eq!(held_lock_count(), 0);
        });
    }

    #[test]
    fn stop_signal_to_exiting_group_preserves_pending_sigcont_and_stop_generation() {
        use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP, SIGTSTP};
        use rvisor_kernel_table::held_lock_count;

        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
            let init = tasks
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let mut child = tasks
                .fork_process(&init.owner, ForkOptions::default(), &thread)
                .unwrap();
            let child_tg = child.thread_group;

            let caught = KernelSigAction {
                handler: 0x40_1000,
                ..KernelSigAction::default()
            };
            tasks
                .sigaction(child_tg, SIGCONT, Some(caught), &thread)
                .unwrap();
            tasks
                .sigprocmask(&mut child.owner, SIG_BLOCK, Some(SigSet::of(SIGCONT)))
                .unwrap();

            assert_eq!(
                tasks.queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread),
                Ok(true)
            );
            assert!(
                tasks
                    .pending_signals(&child.owner, &thread)
                    .contains(SIGCONT)
            );

            let stop_gen_before = tasks.stop_generation(child_tg);
            tasks.initiate_group_exit(child_tg, 0);

            assert_eq!(
                tasks.queue_group_signal(child_tg, SIGTSTP, SigInfo::default(), &thread),
                Ok(false)
            );
            assert_eq!(
                tasks.queue_group_signal(child_tg, SIGSTOP, SigInfo::default(), &thread),
                Ok(false)
            );

            let pending = tasks.pending_signals(&child.owner, &thread);
            assert!(
                pending.contains(SIGCONT),
                "stop signals to an exiting group must not discard pending SIGCONT"
            );
            assert!(!pending.contains(SIGTSTP));
            assert!(!pending.contains(SIGSTOP));
            assert_eq!(
                tasks.stop_generation(child_tg),
                stop_gen_before,
                "stop signals to an exiting group must not advance stop_generation"
            );
            assert_eq!(held_lock_count(), 0);
        });
    }

    #[test]
    fn force_task_signal_runs_job_control_preparation() {
        use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP, SIGTSTP};
        use rvisor_kernel_table::{DeferredList, held_lock_count};

        use crate::process::{GroupStop, WCONTINUED, WNOHANG, wifcontinued};

        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
            let domain = QuiescenceDomain::new();
            let mut thread = domain.register();
            let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
            let init = tasks
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let mut child = tasks
                .fork_process(&init.owner, ForkOptions::default(), &thread)
                .unwrap();
            let child_tg = child.thread_group;

            // 1. Forcing SIGTSTP must flush pending SIGCONT.
            let caught = KernelSigAction {
                handler: 0x40_1000,
                ..KernelSigAction::default()
            };
            tasks
                .sigaction(child_tg, SIGCONT, Some(caught), &thread)
                .unwrap();
            tasks
                .sigprocmask(&mut child.owner, SIG_BLOCK, Some(SigSet::of(SIGCONT)))
                .unwrap();
            assert_eq!(
                tasks.queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread),
                Ok(true)
            );
            assert!(
                tasks
                    .pending_signals(&child.owner, &thread)
                    .contains(SIGCONT)
            );

            assert_eq!(
                tasks.force_task_signal(&mut child.owner, SIGTSTP, SigInfo::default(), &thread),
                Ok(true)
            );
            let pending = tasks.pending_signals(&child.owner, &thread);
            assert!(
                !pending.contains(SIGCONT),
                "forced SIGTSTP must discard pending SIGCONT"
            );
            assert!(pending.contains(SIGTSTP));
            let dequeued = tasks
                .dequeue_deliverable_signal(&child.owner, &thread)
                .expect("forced SIGTSTP deliverable");
            assert_eq!(dequeued.signo, SIGTSTP);

            // 2. Forcing SIGCONT on a stopped group with pending SIGTSTP must end the
            //    group stop, discard pending SIGTSTP, and report WCONTINUED to parent.
            assert_eq!(
                tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
                GroupStop::Started
            );
            assert_eq!(
                tasks.queue_group_signal(child_tg, SIGTSTP, SigInfo::default(), &thread),
                Ok(true)
            );
            assert!(
                tasks
                    .pending_signals(&child.owner, &thread)
                    .contains(SIGTSTP)
            );

            assert_eq!(
                tasks.force_task_signal(&mut child.owner, SIGCONT, SigInfo::default(), &thread),
                Ok(true)
            );
            assert!(
                !tasks.is_group_stopped(child_tg),
                "forced SIGCONT must end active group stop"
            );
            assert!(
                !tasks
                    .pending_signals(&child.owner, &thread)
                    .contains(SIGTSTP),
                "forced SIGCONT must discard pending SIGTSTP"
            );
            let mut deferred = DeferredList::new();
            let waited = tasks
                .wait_for_child(
                    &init.owner,
                    -1,
                    WNOHANG | WCONTINUED,
                    &mut thread,
                    &mut deferred,
                )
                .unwrap()
                .expect("parent must observe WCONTINUED after forced SIGCONT");
            assert!(wifcontinued(waited.wstatus));
            assert_eq!(held_lock_count(), 0);
        });
    }

    #[test]
    fn stale_delayed_continue_report_does_not_resurrect_wcontinued_or_sigchld() {
        use rvisor_kernel_abi::signal::{SIGCHLD, SIGCONT, SIGSTOP};
        use rvisor_kernel_table::{DeferredList, held_lock_count};

        use crate::process::{GroupStop, WCONTINUED, WNOHANG, wifcontinued};

        static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
        with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
            let domain = QuiescenceDomain::new();
            let mut thread = domain.register();
            let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
            let init = tasks
                .spawn_init_process(&thread, TaskHandleSet::default())
                .unwrap();
            let child = tasks
                .fork_process(&init.owner, ForkOptions::default(), &thread)
                .unwrap();
            let child_tg = child.thread_group;

            // Install a caught SIGCHLD handler on parent so SIGCHLD is queued and inspectable.
            let caught = KernelSigAction {
                handler: 0x40_2000,
                ..KernelSigAction::default()
            };
            tasks
                .sigaction(init.thread_group, SIGCHLD, Some(caught), &thread)
                .unwrap();

            // Cycle 1: stop (epoch 1) -> continue (epoch 2).
            assert_eq!(
                tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
                GroupStop::Started
            );
            let _ = tasks
                .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread)
                .unwrap();
            let epoch_period_1 = tasks
                .tg_signal_lock
                .read(&tasks.thread_groups, child_tg)
                .unwrap()
                .read(&tasks.tg_sig_state)
                .stop_continue_epoch;
            assert_eq!(epoch_period_1, 2);

            // Cycle 2: stop (epoch 3) -> continue (epoch 4).
            assert_eq!(
                tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
                GroupStop::Started
            );
            let _ = tasks
                .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread)
                .unwrap();
            let epoch_period_2 = tasks
                .tg_signal_lock
                .read(&tasks.thread_groups, child_tg)
                .unwrap()
                .read(&tasks.tg_sig_state)
                .stop_continue_epoch;
            assert_eq!(epoch_period_2, 4);

            // Parent consumes both WCONTINUED and SIGCHLD from cycle 2.
            let mut deferred = DeferredList::new();
            let waited = tasks
                .wait_for_child(
                    &init.owner,
                    -1,
                    WNOHANG | WCONTINUED,
                    &mut thread,
                    &mut deferred,
                )
                .unwrap()
                .expect("parent must observe cycle-2 WCONTINUED");
            assert!(wifcontinued(waited.wstatus));
            let sig = tasks
                .dequeue_deliverable_signal(&init.owner, &thread)
                .expect("parent must receive SIGCHLD");
            assert_eq!(sig.signo, SIGCHLD);
            assert!(
                !tasks
                    .pending_signals(&init.owner, &thread)
                    .contains(SIGCHLD)
            );
            assert!(
                tasks
                    .wait_for_child(
                        &init.owner,
                        -1,
                        WNOHANG | WCONTINUED,
                        &mut thread,
                        &mut deferred,
                    )
                    .unwrap()
                    .is_none()
            );

            // Delayed continue report from running period 1 arrives now: child is
            // currently running (`stopped == 0`), but its epoch has moved on to 4.
            tasks.report_group_continued(child_tg, epoch_period_1, &thread);

            assert!(
                tasks
                    .wait_for_child(
                        &init.owner,
                        -1,
                        WNOHANG | WCONTINUED,
                        &mut thread,
                        &mut deferred,
                    )
                    .unwrap()
                    .is_none(),
                "stale delayed continue report must not resurrect WAIT_EVENT_CONTINUED"
            );
            assert!(
                !tasks
                    .pending_signals(&init.owner, &thread)
                    .contains(SIGCHLD),
                "stale delayed continue report must not queue an extra SIGCHLD"
            );
            assert_eq!(held_lock_count(), 0);
        });
    }
}
