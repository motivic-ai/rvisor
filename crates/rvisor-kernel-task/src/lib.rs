#![forbid(unsafe_code)]

//! Tasks, signal queues, clocks, credentials, wait table, and narrow wait
//! interface (`rvisor-kernel-task`, Packages R4 & R6 task half).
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
//! - **Clocks & sleep ([`clock`]):** `CLOCK_MONOTONIC`, `CLOCK_REALTIME`, and
//!   friends read strictly through `rvisor_kernel_core::host()` (Rule H1), with
//!   absolute deadlines persisted in [`RestartRecord`].
//! - **Intrusive wait table ([`wait_queue`]):** Container-guarded
//!   `WaitQueue`/`WaitEntry` tables at `LockLevel::WaitQueue` with a closed set
//!   of [`WakeKind`]s (`Task` woken inline; `Epoll`/`Async` deferred onto a
//!   table-backed [`DeferredList`](rvisor_kernel_table::DeferredList) drained
//!   only with zero kernel locks held) and a clone `sandbox_epoch`.
//! - **Narrow two-kind wait interface ([`wait`]):** [`WaitKind::Interruptible`]
//!   (wakes on stop-the-world or unblocked signal) vs [`WaitKind::Short`]
//!   (ignores stop-the-world so mid-commit pager waits are never aborted).
//! - **Signal queues, masks, and handler sets ([`signal`]):** Standard signal
//!   coalescing (`1..=31`), FIFO RT signal queuing (`32..=64`) with `SigInfo`,
//!   unblockable/unignorable `SIGKILL`/`SIGSTOP`, and `CLONE_SIGHAND` shareable
//!   `SignalHandlers` locked at `LockLevel::ThreadGroupSignal` ->
//!   `LockLevel::SignalHandlers` with `execve` copy/reset isolation.

pub mod clock;
pub mod regs;
pub mod restart;
pub mod signal;
pub mod tables;
pub mod wait;
pub mod wait_queue;

pub use clock::{ClockId, Deadline, timespec_to_nanos};
pub use regs::{TaskFpState, TaskGeneralRegs, combine_regs, split_regs};
pub use restart::{
    RESTART_FLAG_ACTIVE, RESTART_FLAG_BYPASS_SECCOMP, RESTART_FLAG_DEADLINE_ARMED,
    RESTART_FLAG_SAVED_SIGMASK, RestartKind, RestartRecord,
};
pub use signal::{
    DEFAULT_MAX_RT_PENDING, DefaultSignalAction, DeliveredSignal, MINSIGSTKSZ_ARM64,
    PendingSignalQueue, PlainSigAction, QueuedSigInfo, SignalActionTable, SignalDisposition,
    SignalQueueItem, default_signal_action, is_disposition_ignored, is_rt_signal, is_std_signal,
    is_uncatchable, is_valid_signal,
};
pub use tables::{
    GroupSignalState, ProcessTreeLinks, SpawnedTask, TASK_FLAG_ALIVE, TASK_FLAG_EXITING,
    TASK_FLAG_STOP_REQUESTED, TaskAtomics, TaskHandleSet, TaskHandles, TaskMeta, TaskPrivateState,
    TaskTables, ThreadGroupAtomics, ThreadGroupMeta,
};
pub use wait::{SleepResult, TaskWaiterTable, WaitKind, WaitResult, WaitTicket};
pub use wait_queue::{
    DeferredAction, DeferredItem, NotifyResult, WAIT_FLAG_EXCLUSIVE, WAIT_FLAG_ONE_SHOT,
    WaitEntrySpec, WaitQueueState, WaitTable, WakeKind,
};
