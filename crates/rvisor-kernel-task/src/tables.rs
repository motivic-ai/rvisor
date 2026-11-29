//! Columnar `Task`, `ThreadGroup`, and `SignalHandlers` tables, task private
//! ownership protocol, narrow wait integration, and R6 signal queues/handlers.

use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESETHAND, SIG_BLOCK, SIG_DFL, SIG_IGN, SIG_SETMASK, SIG_UNBLOCK, SIGKILL,
    SS_DISABLE, SS_ONSTACK, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_arch::arm64::{FpState, GeneralRegs, Regs};
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, FdTable, FsContext, Namespace, SignalHandlers, Task, ThreadGroup,
    WaitQueue,
};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, CachePadded, ClaimedPrivateGuard, ContainerGuardedColumn,
    DeferredList, DeferredPool, FrozenColumn, GlobalLock, GuardedColumn, Handle, ListHead,
    ListLinks, LockColumn, OwnerColumn, OwnershipColumn, OwnershipState, ParkedOwner, Plain,
    PrivateColumn, PrivateOwner, QuiescenceDomain, RegisteredThread, RowWriteGuard, Table,
    TableConfig, TableSet, define_atomic_row, define_plain,
};

use crate::clock::{ClockId, Deadline};
use crate::regs::{TaskFpState, TaskGeneralRegs, combine_regs, split_regs};
use crate::restart::{RESTART_FLAG_ACTIVE, RestartKind, RestartRecord};
use crate::signal::{
    DEFAULT_MAX_RT_PENDING, DeliveredSignal, MINSIGSTKSZ_ARM64, PendingSignalQueue, QueuedSigInfo,
    SignalActionTable, SignalDisposition, SignalQueueItem, default_signal_action,
    is_default_siginfo, is_disposition_ignored, is_rt_signal, is_std_signal, is_uncatchable,
    is_valid_signal,
};
use crate::wait::{SleepResult, TaskWaiterTable, WaitKind, WaitResult, WaitTicket};
use crate::wait_queue::{DeferredAction, DeferredItem, WaitTable, WakeKind};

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
        /// `TASK_FLAG_*` bitmask.
        pub state_flags: AtomicU32,
        /// Recorded task exit code.
        pub exit_code: AtomicI32,
    }
}

define_plain! {
    /// Private per-task kernel state protected by `OwnershipColumn<Task>`
    /// (88 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct TaskPrivateState {
        /// Guest address written/futex-woken on task exit (`set_tid_address`).
        pub clear_child_tid: u64,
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
    assert!(core::mem::size_of::<TaskPrivateState>() == 88);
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
    /// (72 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct GroupSignalState {
        pub pending: PendingSignalQueue,
        pub signal_handlers: Handle<SignalHandlers>,
        pub exiting: u32,
        pub exit_status: i32,
        pub stopped: u32,
        pub stop_signal: i32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<GroupSignalState>() == 72);
};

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

/// Complete columnar task, thread-group, signal, and wait-table subsystem.
pub struct TaskTables {
    table_set: TableSet,
    process_tree_lock: GlobalLock,

    // Task table and columns
    tasks: Table<Task>,
    task_meta: FrozenColumn<Task, TaskMeta>,
    task_handles: AtomicColumn<Task, TaskHandles>,
    task_atomics: AtomicColumn<Task, CachePadded<TaskAtomics>>,
    task_ownership: OwnershipColumn<Task>,
    task_general_regs: PrivateColumn<Task, TaskGeneralRegs>,
    task_fp_state: PrivateColumn<Task, TaskFpState>,
    task_restart: PrivateColumn<Task, RestartRecord>,
    task_private: PrivateColumn<Task, TaskPrivateState>,
    task_tg_owner: OwnerColumn<Task, ThreadGroup>,
    task_tg_links: ContainerGuardedColumn<ThreadGroup, Task, ListLinks<Task>>,
    task_pending: ContainerGuardedColumn<ThreadGroup, Task, PendingSignalQueue>,

    // ThreadGroup table and columns
    thread_groups: Table<ThreadGroup>,
    tg_signal_lock: LockColumn<ThreadGroup>,
    tg_meta: FrozenColumn<ThreadGroup, ThreadGroupMeta>,
    tg_tree: GuardedColumn<ThreadGroup, ProcessTreeLinks>,
    tg_tasks: GuardedColumn<ThreadGroup, ListHead<Task>>,
    tg_sig_state: GuardedColumn<ThreadGroup, GroupSignalState>,
    tg_atomics: AtomicColumn<ThreadGroup, CachePadded<ThreadGroupAtomics>>,

    // Shareable SignalHandlers table (`CLONE_SIGHAND`, counted)
    signal_handlers: Table<SignalHandlers>,
    sh_lock: LockColumn<SignalHandlers>,
    sh_refcount: AtomicColumn<SignalHandlers, CachePadded<AtomicU32>>,
    sh_ignored: AtomicColumn<SignalHandlers, CachePadded<AtomicU64>>,
    sh_actions: GuardedColumn<SignalHandlers, SignalActionTable>,

    // Table-backed pending signal items (`SigInfo`)
    signal_items: Table<SignalQueueItem>,
    si_owner: OwnerColumn<SignalQueueItem, ThreadGroup>,
    si_links: ContainerGuardedColumn<ThreadGroup, SignalQueueItem, ListLinks<SignalQueueItem>>,
    si_info: FrozenColumn<SignalQueueItem, QueuedSigInfo>,

    // Runtime per-task waiter table, wait queues, and unified deferred pool
    waiters: Arc<TaskWaiterTable>,
    wait_table: WaitTable,
    deferred_pool: Arc<DeferredPool<DeferredItem>>,

    next_tid: AtomicU32,
    max_rt_pending: AtomicU32,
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
        let tg_tasks =
            thread_groups.add_guarded_column::<ListHead<Task>>(tg_signal_lock.domain())?;
        let tg_sig_state =
            thread_groups.add_guarded_column::<GroupSignalState>(tg_signal_lock.domain())?;
        let tg_atomics = thread_groups.add_atomic_column::<CachePadded<ThreadGroupAtomics>>()?;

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

        // Shareable SignalHandlers table (`LockLevel::SignalHandlers` nested inside `ThreadGroupSignal`)
        let signal_handlers = table_set.create_table::<SignalHandlers>(config);
        let sh_lock = signal_handlers.add_padded_lock_column(LockLevel::SignalHandlers)?;
        let sh_refcount = signal_handlers.add_atomic_column::<CachePadded<AtomicU32>>()?;
        let sh_ignored = signal_handlers.add_atomic_column::<CachePadded<AtomicU64>>()?;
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
            thread_groups,
            tg_signal_lock,
            tg_meta,
            tg_tree,
            tg_tasks,
            tg_sig_state,
            tg_atomics,
            signal_handlers,
            sh_lock,
            sh_refcount,
            sh_ignored,
            sh_actions,
            signal_items,
            si_owner,
            si_links,
            si_info,
            waiters,
            wait_table,
            deferred_pool,
            next_tid: AtomicU32::new(1),
            max_rt_pending: AtomicU32::new(DEFAULT_MAX_RT_PENDING),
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
        self.spawn_process_inner(Handle::INVALID, sh, thread, handles, SigSet::EMPTY)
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
                let copied = *sh_guard.read(&self.sh_actions);
                drop(sh_guard);
                drop(tg_guard);
                self.alloc_signal_handlers(copied, thread)?
            }
        };

        self.spawn_process_inner(parent_tg, sh, thread, handles, inherited_blocked)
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
        let task = task_draft.publish();
        self.waiters.bind_task(task);

        // Link into ThreadGroup under ProcessTree -> ThreadGroupSignal order.
        {
            let _pt_guard = self.process_tree_lock.write();
            let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                self.waiters.unbind_task(task);
                let _ = self.tasks.free(thread, task);
                return Err(HostError::NotFound);
            };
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
        }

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

    fn spawn_process_inner(
        &self,
        parent_tg: Handle<ThreadGroup>,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
        inherited_blocked: SigSet,
    ) -> Result<SpawnedTask, HostError> {
        let tid = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let tgid = tid;
        let eff_blocked = inherited_blocked.without_uncatchable();

        let mut tg_draft = self.thread_groups.alloc_draft(thread)?;
        let mut task_draft = self.tasks.alloc_draft(thread)?;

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
        self.tg_tasks.init(&mut tg_draft, ListHead::empty());
        self.tg_sig_state.init(
            &mut tg_draft,
            GroupSignalState {
                pending: PendingSignalQueue::zeroed(),
                signal_handlers: sh,
                exiting: 0,
                exit_status: 0,
                stopped: 0,
                stop_signal: 0,
            },
        );
        self.tg_atomics.init(&tg_draft, |a| {
            a.pending_summary.store(0, Ordering::Relaxed);
            a.signal_handlers_hint.store(sh, Ordering::Relaxed);
            a.group_exiting.store(0, Ordering::Relaxed);
            a.live_tasks.store(1, Ordering::Relaxed);
        });

        self.init_task_draft(&mut task_draft, tg_preview, tid, tgid, handles, eff_blocked);

        let tg = tg_draft.publish();
        let task = task_draft.publish();
        debug_assert_eq!(tg, tg_preview);
        debug_assert_eq!(task, task_preview);

        self.waiters.bind_task(task);

        // Attach to ProcessTree and link leader task into ThreadGroup's task list.
        {
            let mut pt_guard = self.process_tree_lock.write();
            if parent_tg.is_valid()
                && let Some(parent_links) =
                    self.tg_tree
                        .read_with(&pt_guard, &self.thread_groups, parent_tg)
            {
                let (pgid, sid) = (parent_links.pgid, parent_links.sid);
                let mut parent_children = parent_links.children;
                if let Some(child_links) =
                    self.tg_tree
                        .write_with(&mut pt_guard, &self.thread_groups, tg)
                {
                    child_links.pgid = pgid;
                    child_links.sid = sid;
                }
                // Link child into parent's children list.
                let old_tail = parent_children.tail;
                if let Some(child_links) =
                    self.tg_tree
                        .write_with(&mut pt_guard, &self.thread_groups, tg)
                {
                    child_links.sibling_links.prev = old_tail;
                    child_links.sibling_links.next = Handle::INVALID;
                }
                if old_tail.is_valid() {
                    if let Some(tail_links) =
                        self.tg_tree
                            .write_with(&mut pt_guard, &self.thread_groups, old_tail)
                    {
                        tail_links.sibling_links.next = tg;
                    }
                } else {
                    parent_children.head = tg;
                }
                parent_children.tail = tg;
                parent_children.len += 1;
                if let Some(p) =
                    self.tg_tree
                        .write_with(&mut pt_guard, &self.thread_groups, parent_tg)
                {
                    p.children = parent_children;
                }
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
        }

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
            a.state_flags.store(TASK_FLAG_ALIVE, Ordering::Relaxed);
            a.exit_code.store(0, Ordering::Relaxed);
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
    }

    /// Exit a task cleanly, freeing its private pending signal queue and
    /// unlinking it from its [`ThreadGroup`].
    ///
    /// Returns `true` if this was the last live task in the thread group.
    pub fn exit_task(
        &self,
        owner: PrivateOwner<Task>,
        exit_code: i32,
        thread: &RegisteredThread,
    ) -> bool {
        let task = owner.handle();
        let Some(meta) = self.task_meta(thread, task) else {
            return false;
        };
        let tg = meta.thread_group;

        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.exit_code.store(exit_code, Ordering::Release);
            a.state_flags.store(TASK_FLAG_EXITING, Ordering::Release);
        }

        owner.unbind(&self.task_ownership, &self.tasks);
        self.waiters.unbind_task(task);

        let mut items_to_free = Vec::new();
        let last_in_group = {
            let _pt_guard = self.process_tree_lock.write();
            if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
                // Drain all pending task-directed SignalQueueItems.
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
                    *self.task_pending.write(
                        &mut tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        task,
                    ) = pending;
                }

                // Unlink task from ThreadGroup's task list.
                let mut list = *tg_guard.read(&self.tg_tasks);
                if self.task_tg_owner.owner_of(&self.tasks, task) == Some(tg) {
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
                remaining == 0
            } else {
                false
            }
        };

        for item in items_to_free {
            let _ = self.signal_items.free(thread, item);
        }
        let _ = self.tasks.free(thread, task);
        last_in_group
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
            let _ = self.waiters.wake_signal(cur);
            cur = next;
        }
    }

    /// Reap an exited [`ThreadGroup`], unlinking it from the process tree,
    /// draining group-pending signals, and releasing its [`SignalHandlers`] ref
    /// onto `deferred` if the refcount reaches zero.
    pub fn reap_thread_group(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<bool, HostError> {
        let mut items_to_free = Vec::new();
        let old_sh = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
            else {
                return Ok(false);
            };
            // Unlink from parent's children list.
            if links.parent.is_valid()
                && let Some(parent_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, links.parent)
                    .copied()
            {
                let mut children = parent_links.children;
                let prev = links.sibling_links.prev;
                let next = links.sibling_links.next;
                if prev.is_valid() {
                    if let Some(p) =
                        self.tg_tree
                            .write_with(&mut pt_guard, &self.thread_groups, prev)
                    {
                        p.sibling_links.next = next;
                    }
                } else {
                    children.head = next;
                }
                if next.is_valid() {
                    if let Some(n) =
                        self.tg_tree
                            .write_with(&mut pt_guard, &self.thread_groups, next)
                    {
                        n.sibling_links.prev = prev;
                    }
                } else {
                    children.tail = prev;
                }
                children.len = children.len.saturating_sub(1);
                if let Some(p) =
                    self.tg_tree
                        .write_with(&mut pt_guard, &self.thread_groups, links.parent)
                {
                    p.children = children;
                }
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
            old_sh
        };

        for item in items_to_free {
            let _ = self.signal_items.free(thread, item);
        }
        if old_sh.is_valid() {
            self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred)?;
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
    /// [`Self::unpark_all`], then win ownership back (`Parked -> Running`).
    ///
    /// Returns `(owner, did_park)`.
    pub fn park_if_stop_requested(
        &self,
        owner: PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> (PrivateOwner<Task>, bool) {
        let task = owner.handle();
        if !thread.is_park_requested() && !self.is_task_stop_requested(task) {
            return (owner, false);
        }
        let parked = self.park_owner(owner);
        thread.park_with(|| {});
        let owner = self.resume_owner(parked);
        (owner, true)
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

    /// Update a claimed task's blocked signal mask (keeps private and atomic
    /// mirror synchronized and strips `SIGKILL`/`SIGSTOP`).
    pub fn set_blocked_mask_claimed(
        &self,
        claim: &mut ClaimedPrivateGuard<'_, Task>,
        mask: SigSet,
    ) {
        let clean = mask.without_uncatchable();
        self.task_private.get_claimed_mut(claim).blocked_mask = clean.0;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, claim.handle()) {
            a.blocked_mask.store(clean.0, Ordering::Release);
        }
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
                    let _ = self.signal_handlers.free(thread, sh);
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
        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("wait_with_ticket called on stale task");
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let domain = Arc::clone(thread.domain());

        self.waiters.block_wait(
            owner,
            thread,
            Some(ticket),
            kind,
            deadline,
            || domain.is_park_requested() || self.is_task_stop_requested(task),
            || self.has_deliverable_signal_fast(task, tg, blocked) || self.is_group_exiting(tg),
        )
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
            _ => fallback_clock.deadline_after(fallback_duration_nanos),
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

        let outcome = self.waiters.block_wait(
            owner,
            thread,
            None,
            WaitKind::Interruptible,
            Some(deadline),
            || domain.is_park_requested() || self.is_task_stop_requested(task),
            || self.has_deliverable_signal_fast(task, tg, blocked) || self.is_group_exiting(tg),
        );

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
                    remaining_nanos: deadline.remaining_nanos(),
                }
            }
            WaitResult::InterruptedBySignal => SleepResult::InterruptedBySignal {
                remaining_nanos: deadline.remaining_nanos(),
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
    #[inline]
    pub fn set_blocked_mask(&self, owner: &mut PrivateOwner<Task>, mask: SigSet) {
        let clean = mask.without_uncatchable();
        self.task_private.get_mut(owner).blocked_mask = clean.0;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, owner.handle()) {
            a.blocked_mask.store(clean.0, Ordering::Release);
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
    pub fn sigaltstack(
        &self,
        owner: &mut PrivateOwner<Task>,
        new_ss: Option<SignalStack>,
        current_sp: u64,
    ) -> Result<SignalStack, Errno> {
        let cur = self.task_private.get(owner).signal_stack();
        let on_stack = (cur.flags & SS_DISABLE) == 0
            && cur.size > 0
            && current_sp >= cur.sp
            && current_sp < cur.sp.saturating_add(cur.size);

        let mut old = cur;
        if on_stack {
            old.flags |= SS_ONSTACK;
        }

        if let Some(ss) = new_ss {
            if on_stack {
                return Err(Errno::EPERM);
            }
            if (ss.flags & !SS_DISABLE) != 0 {
                return Err(Errno::EINVAL);
            }
            let st = self.task_private.get_mut(owner);
            if (ss.flags & SS_DISABLE) != 0 {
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
            let new_sh = sh_draft.publish();

            tg_guard.write(&self.tg_sig_state).signal_handlers = new_sh;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.signal_handlers_hint.store(new_sh, Ordering::Release);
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
    /// - Wakes `task` if the signal is currently unblocked (or `SIGKILL`/`SIGSTOP`).
    pub fn queue_task_signal(
        &self,
        task: Handle<Task>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        self.queue_task_signal_inner(task, signo, &mut info, false, false, thread)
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
        self.queue_task_signal_inner(owner.handle(), signo, &mut info, true, was_blocked, thread)
    }

    fn queue_task_signal_inner(
        &self,
        task: Handle<Task>,
        signo: i32,
        info: &mut SigInfo,
        force: bool,
        force_was_blocked: bool,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        info.signo = signo;

        let Some(meta) = self.task_meta(thread, task) else {
            return Err(Errno::ESRCH);
        };
        let tg = meta.thread_group;

        // Pre-allocate SignalQueueItem draft outside locks ONLY for RT signals or
        // standard signals carrying non-default SigInfo (avoids slot alloc/free on
        // the common standard-signal bitset fast path).
        let needs_item = is_rt_signal(signo) || !is_default_siginfo(info);
        let item_draft = if needs_item {
            let mut draft = self
                .signal_items
                .alloc_draft(thread)
                .map_err(|_| Errno::ENOMEM)?;
            self.si_info
                .init(&mut draft, QueuedSigInfo::from_abi(*info));
            self.si_links.init(&mut draft, ListLinks::unlinked());
            Some(draft)
        } else {
            None
        };

        let max_rt = self.max_rt_pending();
        let mut tg_guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;

        // Verify task still belongs to this ThreadGroup.
        if self.task_tg_owner.owner_of(&self.tasks, task) != Some(tg) {
            return Err(Errno::ESRCH);
        }

        let blocked = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(SigSet::EMPTY, |a| {
                SigSet(a.blocked_mask.load(Ordering::Acquire)).without_uncatchable()
            });

        if force && !is_uncatchable(signo) {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            if let Some(mut sh_guard) = self.sh_lock.write(&self.signal_handlers, sh) {
                let table = sh_guard.write(&self.sh_actions);
                let act = table.get(signo);
                if act.handler == SIG_IGN || force_was_blocked {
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
        } else if !force && !is_uncatchable(signo) && !blocked.contains(signo) {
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
            if pending.rt_count >= max_rt {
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

        if is_uncatchable(signo) || !blocked.contains(signo) {
            let _ = self.waiters.wake_signal(task);
        }

        Ok(true)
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

        let needs_item = is_rt_signal(signo) || !is_default_siginfo(&info);
        let item_draft = if needs_item {
            let mut draft = self
                .signal_items
                .alloc_draft(thread)
                .map_err(|_| Errno::ENOMEM)?;
            self.si_info.init(&mut draft, QueuedSigInfo::from_abi(info));
            self.si_links.init(&mut draft, ListLinks::unlinked());
            Some(draft)
        } else {
            None
        };

        let max_rt = self.max_rt_pending();
        let mut tg_guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;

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
                        && SigSet(a.blocked_mask.load(Ordering::Acquire)).contains(signo)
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
            if pending.rt_count >= max_rt {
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

    /// Read the union of all pending (including currently blocked) signals for
    /// `task` (`rt_sigpending(2)`).
    pub fn pending_signals(&self, owner: &PrivateOwner<Task>, thread: &RegisteredThread) -> SigSet {
        let task = owner.handle();
        let Some(meta) = self.task_meta(thread, task) else {
            return SigSet::EMPTY;
        };
        let task_pend = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let tg_pend = self
            .tg_atomics
            .get_guarded(&self.thread_groups, meta.thread_group)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        SigSet(task_pend | tg_pend)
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

                // Look up disposition under LockLevel::SignalHandlers (nested inside ThreadGroupSignal).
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

                // If SA_RESETHAND is set on a caught signal, atomically reset to SIG_DFL
                // under exclusive SignalHandlers lock (re-reading in case a concurrent
                // CLONE_SIGHAND sigaction just changed it).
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
                            && let Some(ign) =
                                self.sh_ignored.get_guarded(&self.signal_handlers, sh)
                        {
                            ign.fetch_or(SigSet::of(signo).0, Ordering::Release);
                        }
                    }
                }

                if is_disposition_ignored(signo, action) {
                    continue;
                }

                let disposition = if action.handler == SIG_DFL || is_uncatchable(signo) {
                    SignalDisposition::Default(default_signal_action(signo))
                } else {
                    SignalDisposition::Caught
                };

                break Some(DeliveredSignal {
                    signo,
                    info,
                    action,
                    disposition,
                    from_group_queue,
                });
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

    fn alloc_signal_handlers(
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
        Ok(draft.publish())
    }

    fn inc_signal_handlers_ref(&self, sh: Handle<SignalHandlers>) -> Option<u32> {
        let rc = self.sh_refcount.get_guarded(&self.signal_handlers, sh)?;
        let prev = rc.fetch_add(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "inc_signal_handlers_ref on zero refcount");
        Some(prev + 1)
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
    }
}
