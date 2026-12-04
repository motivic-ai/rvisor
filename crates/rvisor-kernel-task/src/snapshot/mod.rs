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

mod capture_restore;
mod codec;
mod single_process;
mod validate;

use core::fmt;
use std::collections::HashMap;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{Handle, PrivateOwner};

use crate::clock::SnapshotClocks;
use crate::creds::{NGROUPS_MAX, TaskCredentials};
use crate::regs::{FpExtState, TaskFpState, TaskGeneralRegs};
use crate::resources::{RLIM_NLIMITS, RLimit, TASK_COMM_LEN};
use crate::restart::RestartRecord;
use crate::signal::{PlainSigAction, QueuedSigInfo};
use crate::tables::{TaskHandleSet, TaskPrivateState, TaskTables};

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

// ============================================================================
// Multi-Process & Multi-Thread TaskTables Snapshot (`RVPT0005`)
// ============================================================================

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
    /// Binary header magic did not match `RVPT0005`.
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

/// Deduplicated [`SignalHandlers`](rvisor_kernel_core::kind::SignalHandlers) snapshot entry.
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

/// Complete multi-process and multi-thread [`TaskTables`] snapshot (`RVPT0005`).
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

#[inline]
pub(super) fn check_bound(
    field: &'static str,
    value: u64,
    max: u64,
) -> Result<(), TaskTreeSnapshotError> {
    if value > max {
        Err(TaskTreeSnapshotError::BoundExceeded { field, value, max })
    } else {
        Ok(())
    }
}
