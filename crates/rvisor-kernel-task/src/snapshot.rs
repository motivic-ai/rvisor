//! Process state a snapshot of a single-task sandbox carries next to the task's
//! registers, [`RestartRecord`](crate::RestartRecord) and
//! [`TaskPrivateState`](crate::TaskPrivateState) (which hold `clear_child_tid`,
//! the robust list, `sigaltstack` and the blocked and saved masks).
//!
//! An explicit record rather than `RVTB0001` table images: restoring the task
//! tables as images needs a `TaskTables` built from restored tables, rewritten
//! handles into the mm tables and rebuilt runtime state (pid index, waiters,
//! futexes), which is the multi-process work. Refused instead of carried: child
//! processes, a changed process group or session, job-control stop, an exiting
//! or killed process, and more than one thread.

use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SigSet};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread, RowWriteGuard};

use crate::creds::{NGROUPS_MAX, TaskCredentials};
use crate::futex::FUTEX_TID_MASK;
use crate::resources::{NR_OPEN_HARD_MAX, RLIM_NLIMITS, RLIMIT_NOFILE, RLimit, TASK_COMM_LEN};
use crate::signal::{PendingSignalQueue, PlainSigAction, QueuedSigInfo};
use crate::tables::TaskTables;

/// Signal dispositions, pending signals, resource limits and identity of the
/// sandbox's only process.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcessSnapshotState {
    /// Dispositions that differ from the default, as `(signo, action)`.
    pub actions: Vec<(i32, PlainSigAction)>,
    /// Thread-directed pending signals in queue order.
    pub task_pending: Vec<QueuedSigInfo>,
    /// Process-directed pending signals in queue order.
    pub group_pending: Vec<QueuedSigInfo>,
    pub limits: [RLimit; RLIM_NLIMITS],
    pub dumpable: u32,
    pub comm: [u8; TASK_COMM_LEN],
    pub pdeathsig: i32,
    pub child_subreaper: bool,
    /// Next thread id the sandbox hands out.
    pub next_tid: u32,
}

impl TaskTables {
    /// Capture `task`'s process state with the world stopped. `Err` names state
    /// the record cannot describe, so the snapshot must be refused.
    pub fn capture_process_snapshot_state(
        &self,
        thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Result<ProcessSnapshotState, &'static str> {
        const GONE: &str = "task exited during capture";
        let meta = self.task_meta(thread, task).ok_or(GONE)?;
        let tg = meta.thread_group;
        if meta.tid != meta.tgid || tg != self.init_thread_group() {
            return Err("the only task left is not the initial thread of the initial process");
        }
        let child_subreaper = {
            let pt = self.process_tree_lock.read();
            let links = self
                .tg_tree
                .read_with(&pt, &self.thread_groups, tg)
                .ok_or(GONE)?;
            if links.children.len != 0 {
                return Err("the process has child processes it has not reaped");
            }
            if (links.pgid, links.sid) != (meta.tgid, meta.tgid) {
                return Err("the process left its initial process group or session");
            }
            self.tg_lifecycle
                .read_with(&pt, &self.thread_groups, tg)
                .ok_or(GONE)?
                .is_child_subreaper
                != 0
        };

        let tg_guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(GONE)?;
        let sig = *tg_guard.read(&self.tg_sig_state);
        if sig.exiting != 0 {
            return Err("the process is exiting");
        }
        if sig.exec_task.is_valid() {
            return Err("the process is in execve de-threading");
        }
        if sig.stopped != 0 {
            return Err("the process is stopped by a job-control signal");
        }
        if tg_guard.read(&self.tg_tasks).len != 1 {
            return Err("the process has threads that have not finished exiting");
        }
        let task_queue = *self
            .task_pending
            .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
            .map_err(|_| GONE)?;
        if (task_queue.pending_mask().0 | sig.pending.pending_mask().0) & SigSet::of(SIGKILL).0 != 0
        {
            return Err("the process is being killed");
        }
        if self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .is_some_and(|a| a.ptrace_resume_sig.load(Ordering::Acquire) != 0)
        {
            return Err("the process has a pending ptrace substitute signal");
        }
        if !self
            .task_credentials_by_handle(thread, task)
            .is_some_and(TaskCredentials::is_root)
            || !self.task_groups(task).is_empty()
        {
            return Err("the process has non-root credentials or supplementary groups");
        }
        let resources = *tg_guard.read(&self.tg_resources);
        let actions = {
            let sh_guard = self
                .sh_lock
                .read(&self.signal_handlers, sig.signal_handlers)
                .ok_or(GONE)?;
            let default = PlainSigAction::default_action();
            sh_guard
                .read(&self.sh_actions)
                .actions
                .iter()
                .enumerate()
                .filter(|&(_, act)| *act != default)
                .map(|(idx, act)| (idx as i32 + 1, *act))
                .collect()
        };

        Ok(ProcessSnapshotState {
            actions,
            task_pending: self.pending_infos_locked(&tg_guard, &task_queue, thread),
            group_pending: self.pending_infos_locked(&tg_guard, &sig.pending, thread),
            limits: resources.limits,
            dumpable: resources.dumpable,
            comm: self.comm(task),
            pdeathsig: self.pdeathsig(task),
            child_subreaper,
            next_tid: self.next_tid.load(Ordering::Relaxed),
        })
    }

    fn pending_infos_locked(
        &self,
        tg_guard: &RowWriteGuard<'_, ThreadGroup>,
        queue: &PendingSignalQueue,
        thread: &RegisteredThread,
    ) -> Vec<QueuedSigInfo> {
        let mut out = Vec::new();
        let pin = thread.pin();
        let mut cur = queue.items.head;
        while cur.is_valid() {
            if let Some(info) = self.si_info.get(&pin, &self.signal_items, cur) {
                out.push(*info);
            }
            cur = self
                .si_links
                .try_read_from_write(tg_guard, &self.si_owner, &self.signal_items, cur)
                .map_or(Handle::INVALID, |l| l.next);
        }
        let bare = queue.pending_std & !u64::from(queue.std_info_mask);
        for signo in 1..=31 {
            if bare & SigSet::of(signo).0 != 0 {
                out.push(QueuedSigInfo {
                    signo,
                    ..QueuedSigInfo::default()
                });
            }
        }
        out
    }

    /// Install `state` on the freshly spawned initial task `owner`. The task's
    /// blocked mask must already be restored, so that blocked signals stay pending.
    pub fn restore_process_snapshot_state(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
        state: &ProcessSnapshotState,
    ) -> Result<(), Errno> {
        let limits_ok = state.limits.iter().all(|l| l.cur <= l.max)
            && state.limits[RLIMIT_NOFILE as usize].max <= NR_OPEN_HARD_MAX;
        if !limits_ok || state.dumpable > 2 || state.next_tid > FUTEX_TID_MASK {
            return Err(Errno::EINVAL);
        }
        let task = owner.handle();
        let tg = self
            .task_meta(thread, task)
            .ok_or(Errno::ESRCH)?
            .thread_group;
        for &(signo, action) in &state.actions {
            self.sigaction(tg, signo, Some(action.to_abi()), thread)?;
        }
        {
            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?;
            let resources = tg_guard.write(&self.tg_resources);
            resources.limits = state.limits;
            resources.dumpable = state.dumpable;
        }
        self.set_comm(task, &state.comm);
        self.set_pdeathsig(task, state.pdeathsig)?;
        self.set_child_subreaper(tg, state.child_subreaper)?;
        self.next_tid.fetch_max(state.next_tid, Ordering::Relaxed);
        for info in &state.task_pending {
            self.queue_task_signal(task, info.signo, info.to_abi(), thread)?;
        }
        for info in &state.group_pending {
            self.queue_group_signal(tg, info.signo, info.to_abi(), thread)?;
        }
        Ok(())
    }
}

// ============================================================================
// Multi-Process & Multi-Thread TaskTables Snapshot (`RVPT0004`)
// ============================================================================

use core::fmt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rvisor_kernel_abi::signal::SS_DISABLE;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, SignalHandlers, WaitQueue};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain, TableConfig, held_lock_count};

use crate::clock::{ClockId, SnapshotClocks};
use crate::process::{ExitStatus, PROC_STATE_ALIVE, PROC_STATE_ZOMBIE, WAIT_EVENT_CONTINUED};
use crate::regs::{
    FpExtState, MAX_FP_EXT_TAIL_BYTES, MIN_FP_EXT_TAIL_BYTES, TaskFpState, TaskGeneralRegs,
};
use crate::restart::{
    RESTART_FLAG_ACTIVE, RESTART_FLAG_BYPASS_SECCOMP, RESTART_FLAG_DEADLINE_ARMED,
    RESTART_FLAG_SAVED_SIGMASK, RestartKind, RestartRecord,
};
use crate::signal::{
    SignalActionTable, is_rt_signal, is_std_signal, is_uncatchable, is_valid_signal,
};
use crate::tables::{TASK_FLAG_ALIVE, TASK_FLAG_EXITING, TaskHandleSet, TaskPrivateState};

/// Bitmask of all valid `RESTART_FLAG_*` bits in [`RestartRecord::flags`].
const VALID_RESTART_FLAGS: u32 = RESTART_FLAG_ACTIVE
    | RESTART_FLAG_DEADLINE_ARMED
    | RESTART_FLAG_SAVED_SIGMASK
    | RESTART_FLAG_BYPASS_SECCOMP;

/// Magic header identifying an rvisor multi-process task-tree snapshot (`RVPT0005`).
pub const TASK_TREE_SNAPSHOT_MAGIC: [u8; 8] = *b"RVPT0005";

/// Strict upper bounds enforced before any `Vec::with_capacity` allocation during decode.
pub const MAX_SNAPSHOT_SIGNAL_HANDLERS: u32 = 65_536;
pub const MAX_SNAPSHOT_THREAD_GROUPS: u32 = 65_536;
pub const MAX_SNAPSHOT_TASKS: u32 = 131_072;
pub const MAX_SNAPSHOT_ACTIONS_PER_TABLE: u32 = 64;
pub const MAX_SNAPSHOT_PENDING_PER_QUEUE: u32 = 4_096;
pub const MAX_SNAPSHOT_MEMBERS_PER_GROUP: u32 = 65_536;
pub const MAX_SNAPSHOT_CHILDREN_PER_GROUP: u32 = 65_536;
pub const MAX_SNAPSHOT_GROUPS_PER_TASK: u32 = NGROUPS_MAX as u32;

/// Errors returned by [`TaskTreeSnapshot`] capture, codec, validation, or restore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TaskTreeSnapshotError {
    /// Entry/exit precondition violated: caller held one or more kernel locks.
    LocksHeld(usize),
    /// No valid live `init` thread group exists in `TaskTables`.
    MissingInitThreadGroup,
    /// A live task in the process tree was not supplied in the caller's `live_owners` slice.
    MissingTaskOwner { tid: u32, tgid: u32 },
    /// The caller supplied duplicate task handles in `live_owners`.
    DuplicateTaskOwner { tid: u32 },
    /// A thread group or task is in an unsupported transient state.
    UnsupportedState { tgid: u32, reason: &'static str },
    /// Underlying host/table allocation error.
    Host(HostError),
    /// Underlying kernel errno during restore.
    Errno(Errno),
    /// Binary header magic did not match `RVPT0004`.
    InvalidMagic,
    /// Input buffer ended before the record was complete.
    Truncated,
    /// Input buffer contained unexpected trailing bytes after the decoded record.
    TrailingBytes(usize),
    /// A decoded count or length exceeded its strict safety bound.
    BoundExceeded {
        field: &'static str,
        value: u64,
        max: u64,
    },
    /// Invalid wire encoding (unknown enum discriminant, non-zero reserved bytes, etc.).
    InvalidEncoding(&'static str),
    /// Structural or semantic invariant violation.
    Validation(&'static str),
}

impl fmt::Display for TaskTreeSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocksHeld(n) => {
                write!(
                    f,
                    "task-tree snapshot requires 0 held kernel locks, found {n}"
                )
            }
            Self::MissingInitThreadGroup => {
                write!(f, "task tables have no live init thread group")
            }
            Self::MissingTaskOwner { tid, tgid } => {
                write!(
                    f,
                    "missing PrivateOwner for live task tid={tid} in thread group tgid={tgid}"
                )
            }
            Self::DuplicateTaskOwner { tid } => {
                write!(f, "duplicate PrivateOwner supplied for task tid={tid}")
            }
            Self::UnsupportedState { tgid, reason } => {
                write!(f, "unsupported snapshot state in tgid={tgid}: {reason}")
            }
            Self::Host(e) => write!(f, "host/table error during task-tree snapshot: {e:?}"),
            Self::Errno(e) => write!(f, "kernel errno during task-tree snapshot: {}", e.raw()),
            Self::InvalidMagic => write!(f, "invalid RVPT0005 task-tree snapshot magic"),
            Self::Truncated => write!(f, "truncated RVPT0005 task-tree snapshot"),
            Self::TrailingBytes(n) => {
                write!(f, "unexpected {n} trailing bytes after RVPT0005 snapshot")
            }
            Self::BoundExceeded { field, value, max } => {
                write!(
                    f,
                    "RVPT0005 bound exceeded for {field}: {value} > max {max}"
                )
            }
            Self::InvalidEncoding(msg) => write!(f, "invalid RVPT0005 encoding: {msg}"),
            Self::Validation(msg) => write!(f, "task-tree snapshot validation failed: {msg}"),
        }
    }
}

impl std::error::Error for TaskTreeSnapshotError {}

impl From<HostError> for TaskTreeSnapshotError {
    fn from(e: HostError) -> Self {
        Self::Host(e)
    }
}

impl From<Errno> for TaskTreeSnapshotError {
    fn from(e: Errno) -> Self {
        Self::Errno(e)
    }
}

/// Caller-mapped portable logical resource IDs for a task's external handles.
///
/// # Scope (Step 3)
/// Carries `address_space_id`, `fs_context_id`, and `fd_table_id`.
/// `TaskHandleSet::{credentials, namespace}` are intentionally outside Step-3
/// scope and are not serialized here; callers that require custom credential
/// or namespace handles supply them via `resolve_handles` during restore.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct TaskResourceIds {
    pub address_space_id: u32,
    pub fs_context_id: u32,
    pub fd_table_id: u32,
}

impl TaskResourceIds {
    /// Default mapping encoding valid handles as 1-based slot indices (`index + 1`)
    /// and [`Handle::INVALID`] as `0`.
    ///
    /// Because slot `0` (`Handle::from_raw_parts(0, 1)`) is a valid first slot in
    /// `rvisor-kernel-table`, 1-based encoding keeps `0` unambiguously reserved for
    /// [`Handle::INVALID`]. Callers decoding these IDs back to slot indices should
    /// subtract `1` when non-zero (or supply their own logical resource ID table).
    #[inline]
    pub const fn from_handle_set(handles: TaskHandleSet) -> Self {
        Self {
            address_space_id: if handles.address_space.is_valid() {
                handles.address_space.index.saturating_add(1)
            } else {
                0
            },
            fs_context_id: if handles.fs_context.is_valid() {
                handles.fs_context.index.saturating_add(1)
            } else {
                0
            },
            fd_table_id: if handles.fd_table.is_valid() {
                handles.fd_table.index.saturating_add(1)
            } else {
                0
            },
        }
    }
}

/// Deduplicated [`SignalHandlers`] snapshot entry.
///
/// Two [`ThreadGroup`]s sharing `CLONE_SIGHAND` reference the same `sighand_id`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SignalHandlersSnapshot {
    pub sighand_id: u32,
    /// Non-default dispositions `(signo, PlainSigAction)` sorted by ascending `signo`.
    pub actions: Vec<(i32, PlainSigAction)>,
}

/// Lifecycle state of a captured [`ThreadGroup`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ThreadGroupLifecycleSnapshot {
    /// Process has at least one live task.
    Alive,
    /// Process has exited and awaits `wait4` / reaping by its parent.
    Zombie {
        /// Encoded Linux `wstatus` (e.g. `(code & 0xff) << 8` or signal status).
        wait_status: i32,
    },
}

/// Snapshot of a single [`ThreadGroup`] (either live or unreaped zombie).
///
/// `ProcessLifecycleState::parent_task` for `__WNOTHREAD` filtering is outside the snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadGroupSnapshot {
    pub tgid: u32,
    /// Parent process `tgid`, or `0` for `init`.
    pub parent_tgid: u32,
    pub pgid: u32,
    pub sid: u32,
    pub sighand_id: u32,
    pub lifecycle: ThreadGroupLifecycleSnapshot,
    /// Uncollected `WAIT_EVENT_CONTINUED` for a live group, or zero.
    pub wait_event_flags: u32,
    pub exit_signal: i32,
    pub is_child_subreaper: bool,
    pub dumpable: u32,
    pub limits: [RLimit; RLIM_NLIMITS],
    /// Process-directed pending signals in queue order.
    pub group_pending: Vec<QueuedSigInfo>,
    /// Live member task TIDs in deterministic order (empty iff `Zombie`).
    pub member_tids: Vec<u32>,
    /// Direct child TGIDs in deterministic order (empty for `Zombie`).
    pub child_tgids: Vec<u32>,
}

/// Snapshot of a single live [`Task`] row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskSnapshot {
    pub tid: u32,
    pub tgid: u32,
    pub comm: [u8; TASK_COMM_LEN],
    pub pdeathsig: i32,
    pub cpu_affinity: u64,
    pub resources: TaskResourceIds,
    pub general_regs: TaskGeneralRegs,
    pub fp_state: TaskFpState,
    /// Optional extended FP/XSAVE state beyond the 528-byte `TaskFpState`
    /// (`None` on arm64, FXSAVE-only hosts, or tasks with no extended state).
    pub fp_ext: Option<FpExtState>,
    pub private_state: TaskPrivateState,
    pub restart: RestartRecord,
    /// Pending signal substituted by a tracer on `PTRACE_CONT` / `PTRACE_DETACH`
    /// (`0` when none).
    pub ptrace_resume_sig: i32,
    /// Per-task Linux UID/GID credentials.
    pub credentials: TaskCredentials,
    /// Per-task supplementary group IDs.
    pub groups: Vec<u32>,
    /// Thread-directed pending signals in queue order.
    pub task_pending: Vec<QueuedSigInfo>,
}

/// Complete multi-process and multi-thread [`TaskTables`] snapshot (`RVPT0004`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskTreeSnapshot {
    pub init_tgid: u32,
    pub next_tid: u32,
    pub sandbox_epoch: u64,
    pub snapshot_clocks: SnapshotClocks,
    pub signal_handlers: Vec<SignalHandlersSnapshot>,
    pub thread_groups: Vec<ThreadGroupSnapshot>,
    pub tasks: Vec<TaskSnapshot>,
}

/// Result returned by [`TaskTables::restore_task_tree_snapshot`].
pub struct RestoredTaskTree {
    pub tables: Arc<TaskTables>,
    pub thread_groups: HashMap<u32, Handle<ThreadGroup>>,
    pub tasks: HashMap<u32, (Handle<Task>, PrivateOwner<Task>)>,
}

// ----------------------------------------------------------------------------
// Validation
// ----------------------------------------------------------------------------

impl TaskTreeSnapshot {
    /// Validate all structural, security, and kernel invariants on this snapshot.
    pub fn validate(&self) -> Result<(), TaskTreeSnapshotError> {
        check_bound(
            "signal_handlers.len",
            self.signal_handlers.len() as u64,
            u64::from(MAX_SNAPSHOT_SIGNAL_HANDLERS),
        )?;
        check_bound(
            "thread_groups.len",
            self.thread_groups.len() as u64,
            u64::from(MAX_SNAPSHOT_THREAD_GROUPS),
        )?;
        check_bound(
            "tasks.len",
            self.tasks.len() as u64,
            u64::from(MAX_SNAPSHOT_TASKS),
        )?;

        if self.init_tgid == 0 || self.init_tgid > FUTEX_TID_MASK {
            return Err(TaskTreeSnapshotError::Validation("invalid init_tgid"));
        }
        if self.next_tid == 0 || self.next_tid > FUTEX_TID_MASK {
            return Err(TaskTreeSnapshotError::Validation("invalid next_tid"));
        }
        if self.thread_groups.is_empty() {
            return Err(TaskTreeSnapshotError::Validation(
                "snapshot has no thread groups",
            ));
        }

        // 1. Validate deduplicated SignalHandlers entries.
        let mut sighand_ids = HashSet::with_capacity(self.signal_handlers.len());
        for sh in &self.signal_handlers {
            if !sighand_ids.insert(sh.sighand_id) {
                return Err(TaskTreeSnapshotError::Validation("duplicate sighand_id"));
            }
            check_bound(
                "signal_handlers.actions.len",
                sh.actions.len() as u64,
                u64::from(MAX_SNAPSHOT_ACTIONS_PER_TABLE),
            )?;
            let mut seen_signos = 0u64;
            for &(signo, _) in &sh.actions {
                if !is_valid_signal(signo) || is_uncatchable(signo) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "invalid or uncatchable signal number in signal_handlers",
                    ));
                }
                let bit = SigSet::of(signo).0;
                if (seen_signos & bit) != 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "duplicate signal number in signal_handlers",
                    ));
                }
                seen_signos |= bit;
            }
        }

        // 2. Validate ThreadGroups and index by tgid.
        let mut tg_index: HashMap<u32, usize> = HashMap::with_capacity(self.thread_groups.len());
        let mut referenced_sighands: HashSet<u32> =
            HashSet::with_capacity(self.signal_handlers.len());
        let mut max_id = 0u32;
        let mut total_member_tids = 0usize;

        for (idx, tg) in self.thread_groups.iter().enumerate() {
            if tg.tgid == 0 || tg.tgid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid tgid"));
            }
            if tg.pgid == 0 || tg.pgid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid pgid"));
            }
            if tg.sid == 0 || tg.sid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid sid"));
            }
            if tg_index.insert(tg.tgid, idx).is_some() {
                return Err(TaskTreeSnapshotError::Validation("duplicate tgid"));
            }
            max_id = max_id.max(tg.tgid).max(tg.pgid).max(tg.sid);

            if !sighand_ids.contains(&tg.sighand_id) {
                return Err(TaskTreeSnapshotError::Validation("dangling sighand_id"));
            }
            referenced_sighands.insert(tg.sighand_id);
            if tg.exit_signal != 0 && !is_valid_signal(tg.exit_signal) {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid exit_signal in thread group",
                ));
            }
            if tg.wait_event_flags != 0
                && (tg.lifecycle != ThreadGroupLifecycleSnapshot::Alive
                    || tg.wait_event_flags != WAIT_EVENT_CONTINUED)
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid wait_event_flags",
                ));
            }
            if tg.dumpable > 2 {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid dumpable value in thread group",
                ));
            }
            let limits_ok = tg.limits.iter().all(|l| l.cur <= l.max)
                && tg.limits[RLIMIT_NOFILE as usize].max <= NR_OPEN_HARD_MAX;
            if !limits_ok {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid rlimits in thread group",
                ));
            }
            check_bound(
                "group_pending.len",
                tg.group_pending.len() as u64,
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            validate_pending_queue(
                &tg.group_pending,
                "out-of-range signal number in group_pending",
                "pending SIGKILL not allowed in group_pending",
                "duplicate standard signal in group_pending",
            )?;

            check_bound(
                "member_tids.len",
                tg.member_tids.len() as u64,
                u64::from(MAX_SNAPSHOT_MEMBERS_PER_GROUP),
            )?;
            check_bound(
                "child_tgids.len",
                tg.child_tgids.len() as u64,
                u64::from(MAX_SNAPSHOT_CHILDREN_PER_GROUP),
            )?;

            match tg.lifecycle {
                ThreadGroupLifecycleSnapshot::Alive => {
                    if tg.member_tids.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "alive thread group has zero live tasks",
                        ));
                    }
                }
                ThreadGroupLifecycleSnapshot::Zombie { .. } => {
                    if !tg.member_tids.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "zombie thread group has live member tasks",
                        ));
                    }
                    if !tg.child_tgids.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "zombie thread group cannot have children",
                        ));
                    }
                    if !tg.group_pending.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "zombie thread group cannot have group_pending signals",
                        ));
                    }
                }
            }

            let mut seen_members = HashSet::with_capacity(tg.member_tids.len());
            for &tid in &tg.member_tids {
                if !seen_members.insert(tid) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "duplicate tid in thread group member_tids",
                    ));
                }
            }
            total_member_tids = total_member_tids.saturating_add(tg.member_tids.len());

            let mut seen_children = HashSet::with_capacity(tg.child_tgids.len());
            for &child in &tg.child_tgids {
                if !seen_children.insert(child) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "duplicate child_tgid in thread group child_tgids",
                    ));
                }
            }
        }

        if referenced_sighands.len() != self.signal_handlers.len() {
            return Err(TaskTreeSnapshotError::Validation(
                "unreferenced signal_handlers entry",
            ));
        }

        // 3. Validate init_tgid, parent links, child links, and acyclicity in O(N).
        let Some(&init_idx) = tg_index.get(&self.init_tgid) else {
            return Err(TaskTreeSnapshotError::Validation(
                "init_tgid missing from thread_groups",
            ));
        };
        let init_tg = &self.thread_groups[init_idx];
        if init_tg.parent_tgid != 0 {
            return Err(TaskTreeSnapshotError::Validation(
                "init thread group must have parent_tgid == 0",
            ));
        }
        if !matches!(init_tg.lifecycle, ThreadGroupLifecycleSnapshot::Alive) {
            return Err(TaskTreeSnapshotError::Validation(
                "init thread group cannot be a zombie",
            ));
        }

        let mut expected_child_counts: HashMap<u32, usize> =
            HashMap::with_capacity(self.thread_groups.len());

        for tg in &self.thread_groups {
            if tg.tgid == self.init_tgid {
                if tg.parent_tgid != 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "init thread group must have parent_tgid == 0",
                    ));
                }
            } else {
                if tg.parent_tgid == 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "non-init thread group has parent_tgid == 0",
                    ));
                }
                let Some(&parent_idx) = tg_index.get(&tg.parent_tgid) else {
                    return Err(TaskTreeSnapshotError::Validation(
                        "dangling parent_tgid reference",
                    ));
                };
                if !matches!(
                    self.thread_groups[parent_idx].lifecycle,
                    ThreadGroupLifecycleSnapshot::Alive
                ) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "zombie thread group cannot be a parent",
                    ));
                }
                *expected_child_counts.entry(tg.parent_tgid).or_insert(0) += 1;
            }

            // Verify every listed child_tgid points back to this parent.
            for &child_tgid in &tg.child_tgids {
                let Some(&child_idx) = tg_index.get(&child_tgid) else {
                    return Err(TaskTreeSnapshotError::Validation(
                        "dangling child_tgid reference",
                    ));
                };
                if self.thread_groups[child_idx].parent_tgid != tg.tgid {
                    return Err(TaskTreeSnapshotError::Validation(
                        "child_tgids inconsistent with parent_tgid",
                    ));
                }
            }
        }

        // 3-state memoized ancestry check (0 = unvisited, 1 = visiting, 2 = verified)
        // proving acyclicity and reachability to init_tgid in strict O(N) time.
        let mut visit_state = vec![0u8; self.thread_groups.len()];
        visit_state[init_idx] = 2;
        let mut path = Vec::new();
        for start_idx in 0..self.thread_groups.len() {
            if visit_state[start_idx] == 2 {
                continue;
            }
            path.clear();
            let mut cur_idx = start_idx;
            loop {
                match visit_state[cur_idx] {
                    2 => break,
                    1 => {
                        return Err(TaskTreeSnapshotError::Validation(
                            "parent-child cycle detected in thread_groups",
                        ));
                    }
                    _ => {
                        visit_state[cur_idx] = 1;
                        path.push(cur_idx);
                        let parent_tgid = self.thread_groups[cur_idx].parent_tgid;
                        if parent_tgid == 0 {
                            return Err(TaskTreeSnapshotError::Validation(
                                "thread group ancestry does not reach init_tgid",
                            ));
                        }
                        let Some(&next_idx) = tg_index.get(&parent_tgid) else {
                            return Err(TaskTreeSnapshotError::Validation(
                                "dangling parent_tgid reference",
                            ));
                        };
                        cur_idx = next_idx;
                    }
                }
            }
            for &idx in &path {
                visit_state[idx] = 2;
            }
        }

        for tg in &self.thread_groups {
            let expected = expected_child_counts.get(&tg.tgid).copied().unwrap_or(0);
            if tg.child_tgids.len() != expected {
                return Err(TaskTreeSnapshotError::Validation(
                    "thread group child_tgids does not match parent_tgid links",
                ));
            }
        }

        // 4. Validate Tasks and member_tids bijection.
        let mut task_index: HashMap<u32, usize> = HashMap::with_capacity(self.tasks.len());
        for (idx, task) in self.tasks.iter().enumerate() {
            if task.tid == 0 || task.tid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid tid"));
            }
            if task_index.insert(task.tid, idx).is_some() {
                return Err(TaskTreeSnapshotError::Validation("duplicate tid"));
            }
            if task.tid != task.tgid && tg_index.contains_key(&task.tid) {
                return Err(TaskTreeSnapshotError::Validation(
                    "non-leader task tid collides with another thread group tgid",
                ));
            }
            max_id = max_id.max(task.tid);

            let Some(&owner_tg_idx) = tg_index.get(&task.tgid) else {
                return Err(TaskTreeSnapshotError::Validation(
                    "task references unknown tgid",
                ));
            };
            if !matches!(
                self.thread_groups[owner_tg_idx].lifecycle,
                ThreadGroupLifecycleSnapshot::Alive
            ) {
                return Err(TaskTreeSnapshotError::Validation(
                    "live task belongs to zombie thread group",
                ));
            }
            if task.pdeathsig != 0 && !is_valid_signal(task.pdeathsig) {
                return Err(TaskTreeSnapshotError::Validation(
                    "out-of-range pdeathsig in task",
                ));
            }
            check_bound(
                "task.groups.len",
                task.groups.len() as u64,
                u64::from(MAX_SNAPSHOT_GROUPS_PER_TASK),
            )?;
            let c = task.credentials;
            if [
                c.ruid, c.euid, c.suid, c.fsuid, c.rgid, c.egid, c.sgid, c.fsgid,
            ]
            .contains(&u32::MAX)
                || task.groups.contains(&u32::MAX)
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid u32::MAX uid/gid in task credentials or groups",
                ));
            }
            if let Some(ref ext) = task.fp_ext {
                if ext.feature_mask == 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "task fp_ext feature_mask must be non-zero when present",
                    ));
                }
                if ext.tail.len() < MIN_FP_EXT_TAIL_BYTES {
                    return Err(TaskTreeSnapshotError::Validation(
                        "task fp_ext tail must contain at least the 64-byte XSAVE header",
                    ));
                }
                check_bound(
                    "task.fp_ext.tail.len",
                    ext.tail.len() as u64,
                    MAX_FP_EXT_TAIL_BYTES as u64,
                )?;
            }
            if task.private_state.sigaltstack_flags != 0
                && task.private_state.sigaltstack_flags != SS_DISABLE
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid sigaltstack_flags in task private_state",
                ));
            }
            if task.private_state.has_saved_sigmask > 1 {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid has_saved_sigmask in task private_state",
                ));
            }
            if RestartKind::from_u32(task.restart.restart_kind).is_none() {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid restart_kind in task RestartRecord",
                ));
            }
            if (task.restart.flags & !VALID_RESTART_FLAGS) != 0 {
                return Err(TaskTreeSnapshotError::Validation(
                    "unknown flags in task RestartRecord",
                ));
            }
            if (task.restart.flags & RESTART_FLAG_DEADLINE_ARMED) != 0
                && ClockId::from_u32(task.restart.clock_id).is_none()
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid clock_id in task RestartRecord",
                ));
            }
            if !task.restart.pinned_wait_queue.is_invalid()
                || !task.restart.pinned_fd0.is_invalid()
                || !task.restart.pinned_fd1.is_invalid()
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "non-invalid raw pinned handle in task RestartRecord",
                ));
            }
            if task.ptrace_resume_sig != 0 {
                if !is_valid_signal(task.ptrace_resume_sig) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "out-of-range signal number in ptrace_resume_sig",
                    ));
                }
                if task.ptrace_resume_sig == SIGKILL {
                    return Err(TaskTreeSnapshotError::Validation(
                        "pending SIGKILL not allowed in ptrace_resume_sig",
                    ));
                }
            }
            check_bound(
                "task_pending.len",
                task.task_pending.len() as u64,
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            validate_pending_queue(
                &task.task_pending,
                "out-of-range signal number in task_pending",
                "pending SIGKILL not allowed in task_pending",
                "duplicate standard signal in task_pending",
            )?;
        }

        if total_member_tids != self.tasks.len() {
            return Err(TaskTreeSnapshotError::Validation(
                "thread_groups member_tids count does not match tasks.len",
            ));
        }
        for tg in &self.thread_groups {
            let mut expected_as_id: Option<u32> = None;
            for &tid in &tg.member_tids {
                let Some(&idx) = task_index.get(&tid) else {
                    return Err(TaskTreeSnapshotError::Validation(
                        "member_tids references missing task",
                    ));
                };
                let task = &self.tasks[idx];
                if task.tgid != tg.tgid {
                    return Err(TaskTreeSnapshotError::Validation(
                        "member_tids task has mismatched tgid",
                    ));
                }
                match expected_as_id {
                    None => expected_as_id = Some(task.resources.address_space_id),
                    Some(as_id) if as_id != task.resources.address_space_id => {
                        return Err(TaskTreeSnapshotError::Validation(
                            "tasks in the same thread group must share address_space_id",
                        ));
                    }
                    Some(_) => {}
                }
            }
        }

        // 5. Verify next_tid strictly exceeds every existing tgid, tid, pgid, and sid.
        if self.next_tid <= max_id {
            return Err(TaskTreeSnapshotError::Validation(
                "next_tid must be strictly greater than all existing tgids, tids, pgids, and sids",
            ));
        }

        Ok(())
    }

    // ------------------------------------------------------------------------
    // Deterministic `RVPT0004` Binary Codec
    // ------------------------------------------------------------------------

    /// Encode this snapshot into the deterministic `RVPT0004` binary wire format.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            60 + self.signal_handlers.len() * 64
                + self.thread_groups.len() * 320
                + self.tasks.len() * 1100,
        );

        // Header (60 bytes)
        out.extend_from_slice(&TASK_TREE_SNAPSHOT_MAGIC);
        put_u32(&mut out, self.init_tgid);
        put_u32(&mut out, self.next_tid);
        put_u64(&mut out, self.sandbox_epoch);
        put_u64(&mut out, self.snapshot_clocks.monotonic_ns);
        put_u64(&mut out, self.snapshot_clocks.realtime_ns);
        put_u64(&mut out, self.snapshot_clocks.boottime_ns);
        put_u32(&mut out, self.signal_handlers.len() as u32);
        put_u32(&mut out, self.thread_groups.len() as u32);
        put_u32(&mut out, self.tasks.len() as u32);

        // SignalHandlers section
        for sh in &self.signal_handlers {
            put_u32(&mut out, sh.sighand_id);
            put_u32(&mut out, sh.actions.len() as u32);
            for &(signo, act) in &sh.actions {
                put_i32(&mut out, signo);
                put_u64(&mut out, act.handler);
                put_u64(&mut out, act.flags);
                put_u64(&mut out, act.restorer);
                put_u64(&mut out, act.mask);
            }
        }

        // ThreadGroups section
        for tg in &self.thread_groups {
            put_u32(&mut out, tg.tgid);
            put_u32(&mut out, tg.parent_tgid);
            put_u32(&mut out, tg.pgid);
            put_u32(&mut out, tg.sid);
            put_u32(&mut out, tg.sighand_id);
            let (tag, wait_status) = match tg.lifecycle {
                ThreadGroupLifecycleSnapshot::Alive => (0u8, 0i32),
                ThreadGroupLifecycleSnapshot::Zombie { wait_status } => (1u8, wait_status),
            };
            out.push(tag);
            out.push(u8::from(tg.is_child_subreaper));
            out.extend_from_slice(&[0u8; 2]);
            put_i32(&mut out, wait_status);
            put_u32(&mut out, tg.wait_event_flags);
            put_i32(&mut out, tg.exit_signal);
            put_u32(&mut out, tg.dumpable);
            for lim in &tg.limits {
                put_u64(&mut out, lim.cur);
                put_u64(&mut out, lim.max);
            }
            put_u32(&mut out, tg.group_pending.len() as u32);
            for info in &tg.group_pending {
                encode_siginfo(&mut out, info);
            }
            put_u32(&mut out, tg.member_tids.len() as u32);
            for &tid in &tg.member_tids {
                put_u32(&mut out, tid);
            }
            put_u32(&mut out, tg.child_tgids.len() as u32);
            for &child in &tg.child_tgids {
                put_u32(&mut out, child);
            }
        }

        // Tasks section
        for task in &self.tasks {
            put_u32(&mut out, task.tid);
            put_u32(&mut out, task.tgid);
            out.extend_from_slice(&task.comm);
            put_i32(&mut out, task.pdeathsig);
            put_u64(&mut out, task.cpu_affinity);
            put_u32(&mut out, task.resources.address_space_id);
            put_u32(&mut out, task.resources.fs_context_id);
            put_u32(&mut out, task.resources.fd_table_id);

            for &reg in &task.general_regs.x {
                put_u64(&mut out, reg);
            }
            put_u64(&mut out, task.general_regs.sp);
            put_u64(&mut out, task.general_regs.pc);
            put_u64(&mut out, task.general_regs.pstate);
            put_u64(&mut out, task.general_regs.tpidr_el0);
            put_u64(&mut out, task.general_regs.orig_x0);

            for pair in &task.fp_state.vregs {
                put_u64(&mut out, pair[0]);
                put_u64(&mut out, pair[1]);
            }
            put_u32(&mut out, task.fp_state.fpsr);
            put_u32(&mut out, task.fp_state.fpcr);
            put_u32(&mut out, task.fp_state.reserved[0]);
            put_u32(&mut out, task.fp_state.reserved[1]);

            match &task.fp_ext {
                None => out.push(0u8),
                Some(ext) => {
                    out.push(1u8);
                    put_u64(&mut out, ext.feature_mask);
                    put_u32(&mut out, ext.tail.len() as u32);
                    out.extend_from_slice(&ext.tail);
                }
            }

            put_u64(&mut out, task.private_state.clear_child_tid);
            put_u64(&mut out, task.private_state.set_child_tid);
            put_u64(&mut out, task.private_state.robust_list_head);
            put_u64(&mut out, task.private_state.robust_list_len);
            put_u64(&mut out, task.private_state.sigaltstack_sp);
            put_u64(&mut out, task.private_state.sigaltstack_size);
            put_u64(&mut out, task.private_state.blocked_mask);
            put_u64(&mut out, task.private_state.saved_sigmask);
            put_u32(&mut out, task.private_state.sigaltstack_flags);
            put_u32(&mut out, task.private_state.has_saved_sigmask);

            put_u64(&mut out, task.restart.pinned_fd0.to_u64());
            put_u64(&mut out, task.restart.pinned_fd1.to_u64());
            put_u64(&mut out, task.restart.pinned_wait_queue.to_u64());
            put_u64(&mut out, task.restart.pinned_aux);
            put_u64(&mut out, task.restart.bytes_transferred);
            put_u64(&mut out, task.restart.deadline_nanos);
            put_u64(&mut out, task.restart.syscall_nr);
            put_u64(&mut out, task.restart.saved_sigmask);
            for &arg in &task.restart.args {
                put_u64(&mut out, arg);
            }
            put_u32(&mut out, task.restart.clock_id);
            put_u32(&mut out, task.restart.flags);
            put_u32(&mut out, task.restart.restart_kind);
            put_u32(&mut out, task.restart.phase);

            put_i32(&mut out, task.ptrace_resume_sig);
            put_u32(&mut out, task.credentials.ruid);
            put_u32(&mut out, task.credentials.euid);
            put_u32(&mut out, task.credentials.suid);
            put_u32(&mut out, task.credentials.fsuid);
            put_u32(&mut out, task.credentials.rgid);
            put_u32(&mut out, task.credentials.egid);
            put_u32(&mut out, task.credentials.sgid);
            put_u32(&mut out, task.credentials.fsgid);
            put_u32(&mut out, task.groups.len() as u32);
            for &gid in &task.groups {
                put_u32(&mut out, gid);
            }
            put_u32(&mut out, task.task_pending.len() as u32);
            for info in &task.task_pending {
                encode_siginfo(&mut out, info);
            }
        }

        out
    }

    /// Decode and strictly validate an `RVPT0004` binary snapshot.
    ///
    /// Enforces hard upper bounds and remaining-byte checks BEFORE any
    /// `Vec::with_capacity` allocation and rejects trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, TaskTreeSnapshotError> {
        let mut r = Reader::new(bytes);

        let magic = r.take_array::<8>()?;
        if magic != TASK_TREE_SNAPSHOT_MAGIC {
            return Err(TaskTreeSnapshotError::InvalidMagic);
        }

        let init_tgid = r.take_u32()?;
        let next_tid = r.take_u32()?;
        let sandbox_epoch = r.take_u64()?;
        let snapshot_clocks = SnapshotClocks {
            monotonic_ns: r.take_u64()?,
            realtime_ns: r.take_u64()?,
            boottime_ns: r.take_u64()?,
        };
        let sh_count = r.take_u32()?;
        let tg_count = r.take_u32()?;
        let task_count = r.take_u32()?;

        // Check bounds AND verify input buffer backs the minimum encoded bytes
        // BEFORE calling `Vec::with_capacity`.
        const MIN_SH_BYTES: usize = 8;
        const MIN_TG_BYTES: usize = 20 + 4 + 16 + RLIM_NLIMITS * 16 + 12;
        const MIN_TASK_BYTES: usize = 48 + 288 + 528 + 1 + 72 + 128 + 4 + 32 + 4 + 4;
        const SIGACTION_BYTES: usize = 36;
        const SIGINFO_BYTES: usize = 124;

        check_bound(
            "signal_handlers_count",
            u64::from(sh_count),
            u64::from(MAX_SNAPSHOT_SIGNAL_HANDLERS),
        )?;
        check_bound(
            "thread_groups_count",
            u64::from(tg_count),
            u64::from(MAX_SNAPSHOT_THREAD_GROUPS),
        )?;
        check_bound(
            "tasks_count",
            u64::from(task_count),
            u64::from(MAX_SNAPSHOT_TASKS),
        )?;

        r.ensure_at_least(
            (sh_count as usize)
                .saturating_mul(MIN_SH_BYTES)
                .saturating_add((tg_count as usize).saturating_mul(MIN_TG_BYTES))
                .saturating_add((task_count as usize).saturating_mul(MIN_TASK_BYTES)),
        )?;

        let mut signal_handlers = Vec::with_capacity(sh_count as usize);
        for _ in 0..sh_count {
            let sighand_id = r.take_u32()?;
            let actions_count = r.take_u32()?;
            check_bound(
                "actions_count",
                u64::from(actions_count),
                u64::from(MAX_SNAPSHOT_ACTIONS_PER_TABLE),
            )?;
            r.ensure_at_least((actions_count as usize).saturating_mul(SIGACTION_BYTES))?;
            let mut actions = Vec::with_capacity(actions_count as usize);
            for _ in 0..actions_count {
                let signo = r.take_i32()?;
                let handler = r.take_u64()?;
                let flags = r.take_u64()?;
                let restorer = r.take_u64()?;
                let mask = r.take_u64()?;
                actions.push((
                    signo,
                    PlainSigAction {
                        handler,
                        flags,
                        restorer,
                        mask,
                    },
                ));
            }
            signal_handlers.push(SignalHandlersSnapshot {
                sighand_id,
                actions,
            });
        }

        let mut thread_groups = Vec::with_capacity(tg_count as usize);
        for _ in 0..tg_count {
            let tgid = r.take_u32()?;
            let parent_tgid = r.take_u32()?;
            let pgid = r.take_u32()?;
            let sid = r.take_u32()?;
            let sighand_id = r.take_u32()?;
            let lifecycle_tag = r.take_u8()?;
            let subreaper_byte = r.take_u8()?;
            let reserved = r.take_array::<2>()?;
            if reserved != [0, 0] {
                return Err(TaskTreeSnapshotError::InvalidEncoding(
                    "non-zero reserved bytes in ThreadGroupSnapshot",
                ));
            }
            let is_child_subreaper = match subreaper_byte {
                0 => false,
                1 => true,
                _ => {
                    return Err(TaskTreeSnapshotError::InvalidEncoding(
                        "invalid boolean byte for is_child_subreaper",
                    ));
                }
            };
            let wait_status = r.take_i32()?;
            let lifecycle = match lifecycle_tag {
                0 => {
                    if wait_status != 0 {
                        return Err(TaskTreeSnapshotError::InvalidEncoding(
                            "alive thread group has non-zero wait_status",
                        ));
                    }
                    ThreadGroupLifecycleSnapshot::Alive
                }
                1 => ThreadGroupLifecycleSnapshot::Zombie { wait_status },
                _ => {
                    return Err(TaskTreeSnapshotError::InvalidEncoding(
                        "unknown ThreadGroupLifecycleSnapshot tag",
                    ));
                }
            };
            let wait_event_flags = r.take_u32()?;
            let exit_signal = r.take_i32()?;
            let dumpable = r.take_u32()?;
            let mut limits = [RLimit::default(); RLIM_NLIMITS];
            for lim in &mut limits {
                lim.cur = r.take_u64()?;
                lim.max = r.take_u64()?;
            }

            let group_pending_count = r.take_u32()?;
            check_bound(
                "group_pending_count",
                u64::from(group_pending_count),
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            r.ensure_at_least((group_pending_count as usize).saturating_mul(SIGINFO_BYTES))?;
            let mut group_pending = Vec::with_capacity(group_pending_count as usize);
            for _ in 0..group_pending_count {
                group_pending.push(decode_siginfo(&mut r)?);
            }

            let member_count = r.take_u32()?;
            check_bound(
                "member_tids_count",
                u64::from(member_count),
                u64::from(MAX_SNAPSHOT_MEMBERS_PER_GROUP),
            )?;
            r.ensure_at_least((member_count as usize).saturating_mul(4))?;
            let mut member_tids = Vec::with_capacity(member_count as usize);
            for _ in 0..member_count {
                member_tids.push(r.take_u32()?);
            }

            let child_count = r.take_u32()?;
            check_bound(
                "child_tgids_count",
                u64::from(child_count),
                u64::from(MAX_SNAPSHOT_CHILDREN_PER_GROUP),
            )?;
            r.ensure_at_least((child_count as usize).saturating_mul(4))?;
            let mut child_tgids = Vec::with_capacity(child_count as usize);
            for _ in 0..child_count {
                child_tgids.push(r.take_u32()?);
            }

            thread_groups.push(ThreadGroupSnapshot {
                tgid,
                parent_tgid,
                pgid,
                sid,
                sighand_id,
                lifecycle,
                wait_event_flags,
                exit_signal,
                is_child_subreaper,
                dumpable,
                limits,
                group_pending,
                member_tids,
                child_tgids,
            });
        }

        let mut tasks = Vec::with_capacity(task_count as usize);
        for _ in 0..task_count {
            let tid = r.take_u32()?;
            let tgid = r.take_u32()?;
            let comm = r.take_array::<TASK_COMM_LEN>()?;
            let pdeathsig = r.take_i32()?;
            let cpu_affinity = r.take_u64()?;
            let resources = TaskResourceIds {
                address_space_id: r.take_u32()?,
                fs_context_id: r.take_u32()?,
                fd_table_id: r.take_u32()?,
            };

            let mut x = [0u64; 31];
            for slot in &mut x {
                *slot = r.take_u64()?;
            }
            let general_regs = TaskGeneralRegs {
                x,
                sp: r.take_u64()?,
                pc: r.take_u64()?,
                pstate: r.take_u64()?,
                tpidr_el0: r.take_u64()?,
                orig_x0: r.take_u64()?,
            };

            let mut vregs = [[0u64; 2]; 32];
            for pair in &mut vregs {
                pair[0] = r.take_u64()?;
                pair[1] = r.take_u64()?;
            }
            let fp_state = TaskFpState {
                vregs,
                fpsr: r.take_u32()?,
                fpcr: r.take_u32()?,
                reserved: [r.take_u32()?, r.take_u32()?],
            };

            let fp_ext = match r.take_u8()? {
                0 => None,
                1 => {
                    let feature_mask = r.take_u64()?;
                    let tail_len = r.take_u32()?;
                    if feature_mask == 0 {
                        return Err(TaskTreeSnapshotError::Validation(
                            "task fp_ext feature_mask must be non-zero when present",
                        ));
                    }
                    if (tail_len as usize) < MIN_FP_EXT_TAIL_BYTES {
                        return Err(TaskTreeSnapshotError::Validation(
                            "task fp_ext tail must contain at least the 64-byte XSAVE header",
                        ));
                    }
                    check_bound(
                        "task.fp_ext.tail.len",
                        u64::from(tail_len),
                        MAX_FP_EXT_TAIL_BYTES as u64,
                    )?;
                    let tail = r.take_bytes(tail_len as usize)?.to_vec();
                    Some(FpExtState { feature_mask, tail })
                }
                _ => {
                    return Err(TaskTreeSnapshotError::InvalidEncoding(
                        "invalid boolean byte for task.fp_ext",
                    ));
                }
            };

            let private_state = TaskPrivateState {
                clear_child_tid: r.take_u64()?,
                set_child_tid: r.take_u64()?,
                robust_list_head: r.take_u64()?,
                robust_list_len: r.take_u64()?,
                sigaltstack_sp: r.take_u64()?,
                sigaltstack_size: r.take_u64()?,
                blocked_mask: r.take_u64()?,
                saved_sigmask: r.take_u64()?,
                deferred: DeferredList::new(),
                sigaltstack_flags: r.take_u32()?,
                has_saved_sigmask: r.take_u32()?,
            };

            let pinned_fd0 = Handle::<FileDescription>::from_u64(r.take_u64()?);
            let pinned_fd1 = Handle::<FileDescription>::from_u64(r.take_u64()?);
            let pinned_wait_queue = Handle::<WaitQueue>::from_u64(r.take_u64()?);
            let pinned_aux = r.take_u64()?;
            let bytes_transferred = r.take_u64()?;
            let deadline_nanos = r.take_u64()?;
            let syscall_nr = r.take_u64()?;
            let saved_sigmask = r.take_u64()?;
            let mut args = [0u64; 6];
            for arg in &mut args {
                *arg = r.take_u64()?;
            }
            let restart = RestartRecord {
                pinned_fd0,
                pinned_fd1,
                pinned_wait_queue,
                pinned_aux,
                bytes_transferred,
                deadline_nanos,
                syscall_nr,
                saved_sigmask,
                args,
                clock_id: r.take_u32()?,
                flags: r.take_u32()?,
                restart_kind: r.take_u32()?,
                phase: r.take_u32()?,
            };

            let ptrace_resume_sig = r.take_i32()?;
            let credentials = TaskCredentials {
                ruid: r.take_u32()?,
                euid: r.take_u32()?,
                suid: r.take_u32()?,
                fsuid: r.take_u32()?,
                rgid: r.take_u32()?,
                egid: r.take_u32()?,
                sgid: r.take_u32()?,
                fsgid: r.take_u32()?,
            };
            let groups_count = r.take_u32()?;
            check_bound(
                "task.groups.len",
                u64::from(groups_count),
                u64::from(MAX_SNAPSHOT_GROUPS_PER_TASK),
            )?;
            r.ensure_at_least((groups_count as usize).saturating_mul(4))?;
            let mut groups = Vec::with_capacity(groups_count as usize);
            for _ in 0..groups_count {
                groups.push(r.take_u32()?);
            }
            let task_pending_count = r.take_u32()?;
            check_bound(
                "task_pending_count",
                u64::from(task_pending_count),
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            r.ensure_at_least((task_pending_count as usize).saturating_mul(SIGINFO_BYTES))?;
            let mut task_pending = Vec::with_capacity(task_pending_count as usize);
            for _ in 0..task_pending_count {
                task_pending.push(decode_siginfo(&mut r)?);
            }

            tasks.push(TaskSnapshot {
                tid,
                tgid,
                comm,
                pdeathsig,
                cpu_affinity,
                resources,
                general_regs,
                fp_state,
                fp_ext,
                private_state,
                restart,
                ptrace_resume_sig,
                credentials,
                groups,
                task_pending,
            });
        }

        if r.remaining() != 0 {
            return Err(TaskTreeSnapshotError::TrailingBytes(r.remaining()));
        }

        let snapshot = Self {
            init_tgid,
            next_tid,
            sandbox_epoch,
            snapshot_clocks,
            signal_handlers,
            thread_groups,
            tasks,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

// ----------------------------------------------------------------------------
// Capture & Restore on `TaskTables`
// ----------------------------------------------------------------------------

struct TreeNodeCapture {
    tg: Handle<ThreadGroup>,
    tgid: u32,
    parent_tgid: u32,
    pgid: u32,
    sid: u32,
    lifecycle: ThreadGroupLifecycleSnapshot,
    wait_event_flags: u32,
    exit_signal: i32,
    is_child_subreaper: bool,
    child_tgids: Vec<u32>,
}

struct PendingTaskCapture {
    task: Handle<Task>,
    tid: u32,
    tgid: u32,
    comm: [u8; TASK_COMM_LEN],
    pdeathsig: i32,
    cpu_affinity: u64,
    handles: TaskHandleSet,
    general_regs: TaskGeneralRegs,
    fp_state: TaskFpState,
    fp_ext: Option<FpExtState>,
    private_state: TaskPrivateState,
    restart: RestartRecord,
    ptrace_resume_sig: i32,
    credentials: TaskCredentials,
    groups: Vec<u32>,
    task_pending: Vec<QueuedSigInfo>,
}

impl TaskTables {
    /// Capture the entire multi-process and multi-thread process tree rooted at
    /// [`Self::init_thread_group`] with the world stopped (`held_lock_count() == 0`).
    ///
    /// - `live_owners` must supply `(Handle<Task>, &PrivateOwner<Task>)` for
    ///   every live task currently present in the process tree.
    /// - `resolve_resources` maps each live task's `(Handle<Task>, TaskHandleSet)`
    ///   to portable [`TaskResourceIds`] (for example `|_, h| TaskResourceIds::from_handle_set(h)`).
    pub fn capture_task_tree_snapshot(
        &self,
        thread: &RegisteredThread,
        live_owners: &[(Handle<Task>, &PrivateOwner<Task>)],
        resolve_resources: impl FnMut(Handle<Task>, TaskHandleSet) -> TaskResourceIds,
    ) -> Result<TaskTreeSnapshot, TaskTreeSnapshotError> {
        // Index caller-provided live task owners and reject mismatches/duplicates.
        let mut owner_map: HashMap<Handle<Task>, &PrivateOwner<Task>> =
            HashMap::with_capacity(live_owners.len());
        for &(handle, owner) in live_owners {
            if owner.handle() != handle {
                return Err(TaskTreeSnapshotError::Validation(
                    "live_owners entry handle does not match PrivateOwner::handle()",
                ));
            }
            if owner_map.insert(handle, owner).is_some() {
                let tid = self.task_meta(thread, handle).map_or(0, |m| m.tid);
                return Err(TaskTreeSnapshotError::DuplicateTaskOwner { tid });
            }
        }

        let snapshot = self.capture_task_tree_snapshot_inner(
            thread,
            |cur, tid, tgid| {
                let owner = *owner_map
                    .get(&cur)
                    .ok_or(TaskTreeSnapshotError::MissingTaskOwner { tid, tgid })?;
                Ok((
                    *self.general_regs(owner),
                    *self.fp_state(owner),
                    self.fp_ext_state(owner),
                    *self.private_state(owner),
                    *self.restart_record(owner),
                ))
            },
            resolve_resources,
        )?;

        if owner_map.len() != snapshot.tasks.len() {
            return Err(TaskTreeSnapshotError::Validation(
                "live_owners contains extra task handles not present in the process tree",
            ));
        }
        Ok(snapshot)
    }

    /// Capture the entire multi-process and multi-thread process tree rooted at
    /// [`Self::init_thread_group`] while every live task is parked under stop-the-world
    /// (`held_lock_count() == 0`).
    /// The caller must exclude host job-control senders throughout this capture.
    ///
    /// Unlike [`Self::capture_task_tree_snapshot`], callers do not need to supply
    /// `&PrivateOwner<Task>` references (which remain on each parked task thread's stack);
    /// each live task's private state is temporarily claimed via [`Self::try_claim_task`].
    pub fn capture_task_tree_snapshot_stopped(
        &self,
        thread: &RegisteredThread,
        resolve_resources: impl FnMut(Handle<Task>, TaskHandleSet) -> TaskResourceIds,
    ) -> Result<TaskTreeSnapshot, TaskTreeSnapshotError> {
        self.capture_task_tree_snapshot_inner(
            thread,
            |cur, tid, tgid| {
                let claim = self
                    .try_claim_task(cur)
                    .ok_or(TaskTreeSnapshotError::MissingTaskOwner { tid, tgid })?;
                Ok((
                    *self.general_regs_claimed(&claim),
                    *self.fp_state_claimed(&claim),
                    self.fp_ext_state_claimed(&claim),
                    *self.private_state_claimed(&claim),
                    *self.restart_record_claimed(&claim),
                ))
            },
            resolve_resources,
        )
    }

    fn capture_task_tree_snapshot_inner(
        &self,
        thread: &RegisteredThread,
        mut read_private: impl FnMut(
            Handle<Task>,
            u32,
            u32,
        ) -> Result<
            (
                TaskGeneralRegs,
                TaskFpState,
                Option<FpExtState>,
                TaskPrivateState,
                RestartRecord,
            ),
            TaskTreeSnapshotError,
        >,
        mut resolve_resources: impl FnMut(Handle<Task>, TaskHandleSet) -> TaskResourceIds,
    ) -> Result<TaskTreeSnapshot, TaskTreeSnapshotError> {
        let held = held_lock_count();
        if held != 0 {
            return Err(TaskTreeSnapshotError::LocksHeld(held));
        }
        if self.exiting_in_flight() != 0 {
            return Err(TaskTreeSnapshotError::UnsupportedState {
                tgid: 0,
                reason: "one or more tasks are currently exiting in flight",
            });
        }

        let init_tg = self.init_thread_group();
        if !init_tg.is_valid() || !self.thread_groups.is_live(init_tg) {
            return Err(TaskTreeSnapshotError::MissingInitThreadGroup);
        }

        // Phase 1: Walk the full process tree under `LockLevel::ProcessTree` (read).
        let (init_tgid, tree_nodes) = {
            let pt_guard = self.process_tree_lock.read();
            let pin = thread.pin();
            let mut visited = HashSet::new();
            let mut queue = VecDeque::new();
            let mut nodes = Vec::new();

            let init_meta = self
                .tg_meta
                .get(&pin, &self.thread_groups, init_tg)
                .ok_or(TaskTreeSnapshotError::MissingInitThreadGroup)?;
            let init_tgid = init_meta.tgid;

            visited.insert(init_tg);
            queue.push_back((init_tg, 0u32));

            while let Some((tg, parent_tgid)) = queue.pop_front() {
                let meta = self.tg_meta.get(&pin, &self.thread_groups, tg).ok_or(
                    TaskTreeSnapshotError::UnsupportedState {
                        tgid: 0,
                        reason: "thread group disappeared during capture",
                    },
                )?;
                let tgid = meta.tgid;
                let links = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .ok_or(TaskTreeSnapshotError::UnsupportedState {
                        tgid,
                        reason: "thread group tree links missing during capture",
                    })?;
                let lc = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .ok_or(TaskTreeSnapshotError::UnsupportedState {
                        tgid,
                        reason: "thread group lifecycle missing during capture",
                    })?;

                let lifecycle = match lc.state {
                    PROC_STATE_ALIVE => ThreadGroupLifecycleSnapshot::Alive,
                    PROC_STATE_ZOMBIE => ThreadGroupLifecycleSnapshot::Zombie {
                        wait_status: lc.wait_status,
                    },
                    _ => {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "thread group is already reaped or in unknown lifecycle state",
                        });
                    }
                };

                if tg == init_tg {
                    if links.parent.is_valid() {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "init thread group has a parent",
                        });
                    }
                    if !matches!(lifecycle, ThreadGroupLifecycleSnapshot::Alive) {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "init thread group is not alive",
                        });
                    }
                }

                let mut child_tgids = Vec::with_capacity(links.children.len() as usize);
                let mut cur = links.children.head;
                while cur.is_valid() {
                    if !visited.insert(cur) {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "cycle detected in process tree children list",
                        });
                    }
                    let child_tgid = self
                        .tg_meta
                        .get(&pin, &self.thread_groups, cur)
                        .ok_or(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "child thread group disappeared during capture",
                        })?
                        .tgid;
                    child_tgids.push(child_tgid);
                    queue.push_back((cur, tgid));
                    cur = self
                        .tg_tree
                        .read_with(&pt_guard, &self.thread_groups, cur)
                        .map_or(Handle::INVALID, |l| l.sibling_links.next);
                }

                nodes.push(TreeNodeCapture {
                    tg,
                    tgid,
                    parent_tgid,
                    pgid: links.pgid,
                    sid: links.sid,
                    lifecycle,
                    wait_event_flags: lc.wait_event_flags,
                    exit_signal: lc.exit_signal,
                    is_child_subreaper: lc.is_child_subreaper != 0,
                    child_tgids,
                });
            }

            (init_tgid, nodes)
        };
        debug_assert_eq!(held_lock_count(), 0);

        // Phase 2: Capture each ThreadGroup's signals, handlers, resources, and member Tasks.
        let mut sighand_ids: HashMap<Handle<SignalHandlers>, u32> = HashMap::new();
        let mut signal_handlers: Vec<SignalHandlersSnapshot> = Vec::new();
        let mut thread_groups: Vec<ThreadGroupSnapshot> = Vec::with_capacity(tree_nodes.len());
        let mut tasks: Vec<TaskSnapshot> = Vec::new();

        for node in tree_nodes {
            let (tg_snap, pending_tasks) = {
                let tg_guard = self
                    .tg_signal_lock
                    .write(&self.thread_groups, node.tg)
                    .ok_or(TaskTreeSnapshotError::UnsupportedState {
                        tgid: node.tgid,
                        reason: "thread group disappeared during capture",
                    })?;
                let sig = *tg_guard.read(&self.tg_sig_state);

                if matches!(node.lifecycle, ThreadGroupLifecycleSnapshot::Alive) {
                    if sig.exiting != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group is exiting",
                        });
                    }
                    if sig.exec_task.is_valid() {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group is in execve de-threading",
                        });
                    }
                    if sig.stopped != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group is stopped by a job-control signal",
                        });
                    }
                    if (sig.pending.pending_mask().0 & SigSet::of(SIGKILL).0) != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group has pending SIGKILL",
                        });
                    }
                }

                // Deduplicate `SignalHandlers` table (`CLONE_SIGHAND` sharing).
                let sighand_id = if let Some(&id) = sighand_ids.get(&sig.signal_handlers) {
                    id
                } else {
                    let sh_guard = self
                        .sh_lock
                        .read(&self.signal_handlers, sig.signal_handlers)
                        .ok_or(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "signal handlers table missing during capture",
                        })?;
                    let default = PlainSigAction::default_action();
                    let actions: Vec<(i32, PlainSigAction)> = sh_guard
                        .read(&self.sh_actions)
                        .actions
                        .iter()
                        .enumerate()
                        .filter(|&(_, act)| *act != default)
                        .map(|(idx, act)| (idx as i32 + 1, *act))
                        .collect();
                    drop(sh_guard);

                    let id = signal_handlers.len() as u32;
                    sighand_ids.insert(sig.signal_handlers, id);
                    signal_handlers.push(SignalHandlersSnapshot {
                        sighand_id: id,
                        actions,
                    });
                    id
                };

                let resources = *tg_guard.read(&self.tg_resources);
                // Zombies never deliver signals; omit any stale group_pending entries.
                let group_pending = match node.lifecycle {
                    ThreadGroupLifecycleSnapshot::Alive => {
                        self.pending_infos_locked(&tg_guard, &sig.pending, thread)
                    }
                    ThreadGroupLifecycleSnapshot::Zombie { .. } => Vec::new(),
                };

                let tasks_head = *tg_guard.read(&self.tg_tasks);
                let mut member_tids = Vec::with_capacity(tasks_head.len() as usize);
                let mut pending_tasks = Vec::with_capacity(tasks_head.len() as usize);

                let mut cur = tasks_head.head;
                while cur.is_valid() {
                    let meta = self.task_meta(thread, cur).ok_or(
                        TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task metadata missing during capture",
                        },
                    )?;
                    let task_atomics = self.task_atomics.get_guarded(&self.tasks, cur).ok_or(
                        TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task atomics missing during capture",
                        },
                    )?;
                    let task_flags = task_atomics.state_flags.load(Ordering::Acquire);
                    if (task_flags & TASK_FLAG_EXITING) != 0 || (task_flags & TASK_FLAG_ALIVE) == 0
                    {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task is exiting or not alive",
                        });
                    }
                    let ptrace_resume_sig = task_atomics.ptrace_resume_sig.load(Ordering::Acquire);
                    if ptrace_resume_sig == SIGKILL {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task has pending ptrace SIGKILL",
                        });
                    }
                    let task_queue = *self
                        .task_pending
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                        .map_err(|_| TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task pending queue inaccessible during capture",
                        })?;
                    if (task_queue.pending_mask().0 & SigSet::of(SIGKILL).0) != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task has pending SIGKILL",
                        });
                    }
                    let (general_regs, fp_state, fp_ext, mut private_state, restart) =
                        read_private(cur, meta.tid, node.tgid)?;
                    if !restart.pinned_wait_queue.is_invalid()
                        || !restart.pinned_fd0.is_invalid()
                        || !restart.pinned_fd1.is_invalid()
                    {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task RestartRecord holds unmapped pinned handles",
                        });
                    }
                    let task_pending = self.pending_infos_locked(&tg_guard, &task_queue, thread);
                    private_state.deferred = DeferredList::new();

                    member_tids.push(meta.tid);
                    pending_tasks.push(PendingTaskCapture {
                        task: cur,
                        tid: meta.tid,
                        tgid: meta.tgid,
                        comm: self.comm(cur),
                        pdeathsig: self.pdeathsig(cur),
                        cpu_affinity: self.cpu_affinity(cur),
                        handles: self.task_handles(thread, cur).unwrap_or_default(),
                        general_regs,
                        fp_state,
                        fp_ext,
                        private_state,
                        restart,
                        ptrace_resume_sig,
                        credentials: self
                            .task_credentials_by_handle(thread, cur)
                            .unwrap_or(TaskCredentials::ROOT),
                        groups: self.task_groups(cur),
                        task_pending,
                    });

                    cur = self
                        .task_tg_links
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                        .map_or(Handle::INVALID, |l| l.next);
                }

                match node.lifecycle {
                    ThreadGroupLifecycleSnapshot::Alive if member_tids.is_empty() => {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "alive thread group has zero live tasks",
                        });
                    }
                    ThreadGroupLifecycleSnapshot::Zombie { .. } if !member_tids.is_empty() => {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "zombie thread group still has live tasks",
                        });
                    }
                    _ => {}
                }

                let tg_snap = ThreadGroupSnapshot {
                    tgid: node.tgid,
                    parent_tgid: node.parent_tgid,
                    pgid: node.pgid,
                    sid: node.sid,
                    sighand_id,
                    lifecycle: node.lifecycle,
                    wait_event_flags: node.wait_event_flags,
                    exit_signal: node.exit_signal,
                    is_child_subreaper: node.is_child_subreaper,
                    dumpable: resources.dumpable,
                    limits: resources.limits,
                    group_pending,
                    member_tids,
                    child_tgids: node.child_tgids,
                };
                (tg_snap, pending_tasks)
            };
            // `tg_guard` is dropped before invoking caller's `resolve_resources` closure.
            debug_assert_eq!(held_lock_count(), 0);

            thread_groups.push(tg_snap);
            for pt in pending_tasks {
                let resources = resolve_resources(pt.task, pt.handles);
                tasks.push(TaskSnapshot {
                    tid: pt.tid,
                    tgid: pt.tgid,
                    comm: pt.comm,
                    pdeathsig: pt.pdeathsig,
                    cpu_affinity: pt.cpu_affinity,
                    resources,
                    general_regs: pt.general_regs,
                    fp_state: pt.fp_state,
                    fp_ext: pt.fp_ext,
                    private_state: pt.private_state,
                    restart: pt.restart,
                    ptrace_resume_sig: pt.ptrace_resume_sig,
                    credentials: pt.credentials,
                    groups: pt.groups,
                    task_pending: pt.task_pending,
                });
            }
        }

        let snapshot = TaskTreeSnapshot {
            init_tgid,
            next_tid: self.next_tid.load(Ordering::Relaxed),
            sandbox_epoch: self.sandbox_epoch(),
            snapshot_clocks: self.capture_snapshot_clocks(),
            signal_handlers,
            thread_groups,
            tasks,
        };
        snapshot.validate()?;
        debug_assert_eq!(held_lock_count(), 0);
        Ok(snapshot)
    }

    /// Reconstruct a fresh [`TaskTables`] from a validated [`TaskTreeSnapshot`],
    /// preserving exact `tgid`/`tid`/`pgid`/`sid`/parent-child links,
    /// `CLONE_SIGHAND` sharing, unreaped zombie `wstatus`/`exit_signal`,
    /// registers, FP state, `TaskPrivateState`, `RestartRecord`, pending
    /// signals, `next_tid`, `ClockRebase`, and `sandbox_epoch`.
    ///
    /// Enforces `held_lock_count() == 0` at entry and exit.
    pub fn restore_task_tree_snapshot(
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
        thread: &RegisteredThread,
        snapshot: &TaskTreeSnapshot,
        mut resolve_handles: impl FnMut(u32, TaskResourceIds) -> TaskHandleSet,
    ) -> Result<RestoredTaskTree, TaskTreeSnapshotError> {
        let held = held_lock_count();
        if held != 0 {
            return Err(TaskTreeSnapshotError::LocksHeld(held));
        }

        snapshot.validate()?;

        let tables = Arc::new(TaskTables::with_config(quiescence, config)?);
        let max_rt_needed = snapshot
            .thread_groups
            .iter()
            .map(|tg| {
                tg.group_pending
                    .iter()
                    .filter(|info| is_rt_signal(info.signo))
                    .count() as u32
            })
            .chain(snapshot.tasks.iter().map(|t| {
                t.task_pending
                    .iter()
                    .filter(|info| is_rt_signal(info.signo))
                    .count() as u32
            }))
            .max()
            .unwrap_or(0);
        if max_rt_needed > tables.max_rt_pending() {
            tables.set_max_rt_pending(max_rt_needed);
        }
        tables
            .clock_rebase()
            .rebase_from_snapshot(snapshot.snapshot_clocks);
        tables.sync_sandbox_epoch(snapshot.sandbox_epoch);

        // 1. Allocate deduplicated `SignalHandlers` rows (each starts with refcount = 1).
        let mut sighand_handles: HashMap<u32, Handle<SignalHandlers>> =
            HashMap::with_capacity(snapshot.signal_handlers.len());
        let mut sighand_assigned: HashMap<u32, usize> =
            HashMap::with_capacity(snapshot.signal_handlers.len());
        for sh_snap in &snapshot.signal_handlers {
            let mut action_table = SignalActionTable::default();
            for &(signo, act) in &sh_snap.actions {
                action_table.set(signo, act.to_abi());
            }
            let handle = tables.alloc_signal_handlers(action_table, thread)?;
            sighand_handles.insert(sh_snap.sighand_id, handle);
            sighand_assigned.insert(sh_snap.sighand_id, 0);
        }

        // 2. Index snapshots and compute topological parent-before-child order.
        let tg_by_id: HashMap<u32, &ThreadGroupSnapshot> = snapshot
            .thread_groups
            .iter()
            .map(|tg| (tg.tgid, tg))
            .collect();
        let task_by_tid: HashMap<u32, &TaskSnapshot> =
            snapshot.tasks.iter().map(|t| (t.tid, t)).collect();

        let mut topo_order = Vec::with_capacity(snapshot.thread_groups.len());
        topo_order.push(snapshot.init_tgid);
        let mut cursor = 0usize;
        while cursor < topo_order.len() {
            let cur_tgid = topo_order[cursor];
            cursor += 1;
            for &child_tgid in &tg_by_id[&cur_tgid].child_tgids {
                topo_order.push(child_tgid);
            }
        }
        debug_assert_eq!(topo_order.len(), snapshot.thread_groups.len());

        // 3. Reconstruct each ThreadGroup and its member Tasks in topological order.
        let mut restored_tgs: HashMap<u32, Handle<ThreadGroup>> =
            HashMap::with_capacity(snapshot.thread_groups.len());
        let mut restored_tasks: HashMap<u32, (Handle<Task>, PrivateOwner<Task>)> =
            HashMap::with_capacity(snapshot.tasks.len());

        for tgid in topo_order {
            let tg_snap = tg_by_id[&tgid];
            let sh = sighand_handles[&tg_snap.sighand_id];
            let assigned = sighand_assigned.get_mut(&tg_snap.sighand_id).unwrap();
            if *assigned > 0 {
                tables
                    .inc_signal_handlers_ref(sh)
                    .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
            }
            *assigned += 1;

            let parent_tg = if tg_snap.parent_tgid == 0 {
                Handle::INVALID
            } else {
                restored_tgs[&tg_snap.parent_tgid]
            };

            match tg_snap.lifecycle {
                ThreadGroupLifecycleSnapshot::Alive => {
                    let leader_is_member = tg_snap.member_tids.contains(&tg_snap.tgid);
                    let (leader_handles, leader_blocked) = if leader_is_member {
                        let leader_snap = task_by_tid[&tg_snap.tgid];
                        (
                            resolve_handles(leader_snap.tid, leader_snap.resources),
                            SigSet(leader_snap.private_state.blocked_mask).without_uncatchable(),
                        )
                    } else {
                        (TaskHandleSet::default(), SigSet::EMPTY)
                    };

                    tables.next_tid.store(tg_snap.tgid, Ordering::Relaxed);
                    let mut spawned = tables.spawn_process_inner(
                        parent_tg,
                        sh,
                        tg_snap.exit_signal,
                        thread,
                        leader_handles,
                        leader_blocked,
                    )?;
                    let tg = spawned.thread_group;
                    if tg_snap.parent_tgid == 0 {
                        tables.init_tg.store(tg, Ordering::Release);
                    }

                    // Restore ThreadGroup tree, lifecycle, and resource attributes.
                    apply_tg_attributes(&tables, tg, tg_snap)?;

                    let mut temp_leader_owner = if leader_is_member {
                        let leader_snap = task_by_tid[&tg_snap.tgid];
                        restore_task_fields(&tables, &mut spawned.owner, leader_snap)?;
                        restored_tasks.insert(tg_snap.tgid, (spawned.task, spawned.owner));
                        None
                    } else {
                        Some(spawned.owner)
                    };

                    for &tid in &tg_snap.member_tids {
                        if tid == tg_snap.tgid {
                            continue;
                        }
                        let task_snap = task_by_tid[&tid];
                        let handles = resolve_handles(tid, task_snap.resources);
                        let blocked =
                            SigSet(task_snap.private_state.blocked_mask).without_uncatchable();
                        tables.next_tid.store(tid, Ordering::Relaxed);
                        let mut child = tables.clone_thread(tg, blocked, thread, handles)?;
                        restore_task_fields(&tables, &mut child.owner, task_snap)?;
                        restored_tasks.insert(tid, (child.task, child.owner));
                    }

                    if let Some(temp_owner) = temp_leader_owner.take() {
                        // Leader thread had already exited while worker threads stayed alive.
                        let _ =
                            tables.exit_task_with_status(temp_owner, ExitStatus::Normal(0), thread);
                    }

                    // Queue task-directed and group-directed pending signals AFTER all
                    // member tasks and their blocked masks are restored.
                    for &tid in &tg_snap.member_tids {
                        let task_handle = restored_tasks[&tid].0;
                        for info in &task_by_tid[&tid].task_pending {
                            tables.queue_task_signal(
                                task_handle,
                                info.signo,
                                info.to_abi(),
                                thread,
                            )?;
                        }
                    }
                    for info in &tg_snap.group_pending {
                        tables.queue_group_signal(tg, info.signo, info.to_abi(), thread)?;
                    }

                    restored_tgs.insert(tg_snap.tgid, tg);
                }

                ThreadGroupLifecycleSnapshot::Zombie { wait_status } => {
                    // Spawn temporarily with `exit_signal = 0` so transitioning to Zombie
                    // does NOT deliver a spurious `SIGCHLD` to the parent.
                    tables.next_tid.store(tg_snap.tgid, Ordering::Relaxed);
                    let spawned = tables.spawn_process_inner(
                        parent_tg,
                        sh,
                        0,
                        thread,
                        TaskHandleSet::default(),
                        SigSet::EMPTY,
                    )?;
                    let tg = spawned.thread_group;
                    apply_tg_attributes(&tables, tg, tg_snap)?;

                    let _ = tables.exit_task_with_status(
                        spawned.owner,
                        ExitStatus::RawWstatus(wait_status),
                        thread,
                    );

                    // Restore configured `exit_signal` on the zombie for `wait4` filtering.
                    {
                        let mut pt_guard = tables.process_tree_lock.write();
                        if let Some(lc) =
                            tables
                                .tg_lifecycle
                                .write_with(&mut pt_guard, &tables.thread_groups, tg)
                        {
                            lc.exit_signal = tg_snap.exit_signal;
                        }
                    }

                    // Zombies never deliver signals; `validate()` already rejects
                    // non-empty zombie `group_pending`.
                    debug_assert!(tg_snap.group_pending.is_empty());

                    restored_tgs.insert(tg_snap.tgid, tg);
                }
            }
        }

        // Release any unreferenced `SignalHandlers` rows so zero slots leak.
        for (&sighand_id, &count) in &sighand_assigned {
            if count == 0 {
                tables.release_signal_handlers_direct(sighand_handles[&sighand_id], thread);
            }
        }

        tables.next_tid.store(snapshot.next_tid, Ordering::Release);
        tables.rebuild_pid_index(thread);

        debug_assert_eq!(held_lock_count(), 0);
        Ok(RestoredTaskTree {
            tables,
            thread_groups: restored_tgs,
            tasks: restored_tasks,
        })
    }
}

fn apply_tg_attributes(
    tables: &TaskTables,
    tg: Handle<ThreadGroup>,
    snap: &ThreadGroupSnapshot,
) -> Result<(), TaskTreeSnapshotError> {
    {
        let mut pt_guard = tables.process_tree_lock.write();
        let links = tables
            .tg_tree
            .write_with(&mut pt_guard, &tables.thread_groups, tg)
            .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
        links.pgid = snap.pgid;
        links.sid = snap.sid;
        let lc = tables
            .tg_lifecycle
            .write_with(&mut pt_guard, &tables.thread_groups, tg)
            .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
        lc.wait_event_flags = snap.wait_event_flags;
        lc.is_child_subreaper = u32::from(snap.is_child_subreaper);
    }
    {
        let mut tg_guard = tables
            .tg_signal_lock
            .write(&tables.thread_groups, tg)
            .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
        let res = tg_guard.write(&tables.tg_resources);
        res.limits = snap.limits;
        res.dumpable = snap.dumpable;
    }
    Ok(())
}

fn restore_task_fields(
    tables: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    snap: &TaskSnapshot,
) -> Result<(), TaskTreeSnapshotError> {
    let task = owner.handle();
    tables.set_comm(task, &snap.comm);
    tables.set_pdeathsig(task, snap.pdeathsig)?;
    tables.set_cpu_affinity(task, snap.cpu_affinity)?;
    tables.set_task_credentials(owner, snap.credentials);
    tables.set_task_groups(owner, snap.groups.clone());
    *tables.general_regs_mut(owner) = snap.general_regs;
    *tables.fp_state_mut(owner) = snap.fp_state;
    tables.set_fp_ext_state(owner, snap.fp_ext.clone());
    *tables.restart_record_mut(owner) = snap.restart;
    {
        let st = tables.private_state_mut(owner);
        *st = snap.private_state;
        st.deferred = DeferredList::new();
    }
    tables.set_blocked_mask(owner, SigSet(snap.private_state.blocked_mask));
    if let Some(a) = tables.task_atomics.get_guarded(&tables.tasks, task) {
        a.robust_list_head
            .store(snap.private_state.robust_list_head, Ordering::Release);
        a.robust_list_len
            .store(snap.private_state.robust_list_len, Ordering::Release);
        a.ptrace_resume_sig
            .store(snap.ptrace_resume_sig, Ordering::Release);
    }
    Ok(())
}

// ----------------------------------------------------------------------------
// Validation & Binary Codec Helpers
// ----------------------------------------------------------------------------

fn validate_pending_queue(
    queue: &[QueuedSigInfo],
    err_invalid: &'static str,
    err_sigkill: &'static str,
    err_dup_std: &'static str,
) -> Result<(), TaskTreeSnapshotError> {
    let mut seen_std = 0u64;
    for info in queue {
        if !is_valid_signal(info.signo) {
            return Err(TaskTreeSnapshotError::Validation(err_invalid));
        }
        if info.signo == SIGKILL {
            return Err(TaskTreeSnapshotError::Validation(err_sigkill));
        }
        if is_std_signal(info.signo) {
            let bit = SigSet::of(info.signo).0;
            if (seen_std & bit) != 0 {
                return Err(TaskTreeSnapshotError::Validation(err_dup_std));
            }
            seen_std |= bit;
        }
    }
    Ok(())
}

#[inline]
fn check_bound(field: &'static str, value: u64, max: u64) -> Result<(), TaskTreeSnapshotError> {
    if value > max {
        Err(TaskTreeSnapshotError::BoundExceeded { field, value, max })
    } else {
        Ok(())
    }
}

#[inline]
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn encode_siginfo(out: &mut Vec<u8>, info: &QueuedSigInfo) {
    put_i32(out, info.signo);
    put_i32(out, info.errno);
    put_i32(out, info.code);
    out.extend_from_slice(&info.fields);
}

fn decode_siginfo(r: &mut Reader<'_>) -> Result<QueuedSigInfo, TaskTreeSnapshotError> {
    Ok(QueuedSigInfo {
        signo: r.take_i32()?,
        errno: r.take_i32()?,
        code: r.take_i32()?,
        _pad: 0,
        fields: r.take_array::<112>()?,
    })
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[inline]
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline]
    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    #[inline]
    fn ensure_at_least(&self, n: usize) -> Result<(), TaskTreeSnapshotError> {
        if self.remaining() < n {
            Err(TaskTreeSnapshotError::Truncated)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn take_u8(&mut self) -> Result<u8, TaskTreeSnapshotError> {
        self.ensure_at_least(1)?;
        let b = self.bytes[self.pos];
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], TaskTreeSnapshotError> {
        self.ensure_at_least(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(&self.bytes[self.pos..self.pos + N]);
        self.pos += N;
        Ok(arr)
    }

    #[inline]
    fn take_bytes(&mut self, n: usize) -> Result<&'a [u8], TaskTreeSnapshotError> {
        self.ensure_at_least(n)?;
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    #[inline]
    fn take_u32(&mut self) -> Result<u32, TaskTreeSnapshotError> {
        Ok(u32::from_le_bytes(self.take_array::<4>()?))
    }

    #[inline]
    fn take_i32(&mut self) -> Result<i32, TaskTreeSnapshotError> {
        Ok(i32::from_le_bytes(self.take_array::<4>()?))
    }

    #[inline]
    fn take_u64(&mut self) -> Result<u64, TaskTreeSnapshotError> {
        Ok(u64::from_le_bytes(self.take_array::<8>()?))
    }
}
