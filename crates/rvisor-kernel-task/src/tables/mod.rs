//! Columnar `Task`, `ThreadGroup`, and `SignalHandlers` tables, task private
//! ownership protocol, narrow wait integration, and R6 signal queues/handlers.

mod lifecycle;
mod private;
mod signal_delivery;
mod signal_handlers;
mod signal_queue;
mod wait;

#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::Duration;

use rvisor_kernel_abi::signal::{SS_DISABLE, SigSet, SignalStack};
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, FdTable, FsContext, Namespace, SignalHandlers, Task, ThreadGroup,
    WaitQueue,
};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, CachePadded, ContainerGuardedColumn, DeferredList, DeferredPool,
    FrozenColumn, GlobalLock, GuardedColumn, Handle, ListHead, ListLinks, LockColumn, OwnerColumn,
    OwnershipColumn, Plain, PrivateColumn, PrivateOwner, QuiescenceDomain, RegisteredThread, Table,
    TableConfig, TableSet, define_atomic_row, define_plain,
};

use crate::caps::TaskCaps;
use crate::clock::{ClockId, ClockOffsets, ClockRebase, SnapshotClocks};
use crate::cputime::{GroupCpuTime, TaskCpuTime};
use crate::creds::TaskCredsRow;
use crate::futex::FutexTable;
use crate::itimer::GroupItimers;
use crate::process::ProcessLifecycleState;
use crate::regs::{FpExtState, TaskFpState, TaskGeneralRegs};
use crate::resources::{GroupResources, TaskIdentity};
use crate::restart::RestartRecord;
use crate::signal::{
    DEFAULT_MAX_RT_PENDING, PendingSignalQueue, QueuedSigInfo, SignalActionTable, SignalQueueItem,
};
use crate::wait::TaskWaiterTable;
use crate::wait_queue::{DeferredItem, NotifyResult, WaitTable};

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
}

#[cfg(test)]
std::thread_local! {
    pub(super) static AFTER_CONTINUE_REPORT_HOOK: core::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        core::cell::RefCell::new(None);
}

#[cfg(test)]
pub(super) fn run_after_continue_report_hook() {
    let hook = AFTER_CONTINUE_REPORT_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}
