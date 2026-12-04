//! Linux readiness multiplexing: `poll(2)` / `select(2)` and `epoll(7)` (`epoll_create1`,
//! `epoll_ctl`, `epoll_wait`) locked at [`rvisor_kernel_core::LockLevel::EpollReady`] (130).
//!
//! # Lock Order & Deferred Wakeups (Issue #13)
//! - Global lock order: `PipeOrSocket (120) < EpollReady (130) < WaitQueue (150)`.
//! - Subsystems (`pipe`, `pty`, `eventfd`) notify `WaitTable` under `PipeOrSocket (120)`
//!   -> `WaitQueue (150)`, pushing `WakeKind::Epoll` entries onto a `DeferredList`.
//! - `EpollRegistry::drain_deferred` executes strictly with `held_lock_count() == 0`,
//!   locking each target epoll instance at `EpollReady (130)`, recording readiness, and
//!   notifying its `WaitQueue (150)` (chaining any nested epoll-in-epoll wakeups onto
//!   the next deferred pass without ever holding two `EpollReady` locks simultaneously).
//! - `epoll_wait` and `epoll_ctl` NEVER invoke `FileOps::poll_readiness` (which may lock
//!   `PipeOrSocket = 120`) while holding `EpollReady (130)`.
//! - **M3 Clone Rescan (Hazard A:F9.3):** each epoll instance caches `last_sandbox_epoch`
//!   and rescans all registered non-disabled interests whenever `wait_table.sandbox_epoch()`
//!   advances.

mod ctl;
mod graph;
mod poll;
mod registry;
mod wait;

use core::sync::atomic::AtomicU64;
use std::sync::{Arc, Weak};

pub use rvisor_kernel_abi::epoll::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLERR, EPOLLET, EPOLLEXCLUSIVE,
    EPOLLHUP, EPOLLIN, EPOLLMSG, EPOLLNVAL, EPOLLONESHOT, EPOLLOUT, EPOLLPRI, EPOLLRDBAND,
    EPOLLRDHUP, EPOLLRDNORM, EPOLLWAKEUP, EPOLLWRBAND, EPOLLWRNORM,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, Task};
use rvisor_kernel_table::{DeferredList, Handle, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::abi::PollEvents;
use crate::file::PollPin;
use crate::ops::{FileKind, FileOpContext, FileOps, ReadinessListener};
use crate::vfs::Vfs;

pub use poll::{PollFd, PollOutcome, SelectReady, poll_fds, select_fds};
pub use registry::EpollRegistry;

/// Maximum permitted nested epoll-in-epoll chain depth (`depth > 5` returns `ELOOP`).
pub const MAX_EPOLL_NESTING_DEPTH: usize = 5;

/// Maximum deferred-drain propagation hops (safely above `MAX_EPOLL_NESTING_DEPTH`).
pub(super) const MAX_DEFERRED_HOPS: usize = 16;

/// Architecture-neutral epoll event payload (`rvisor-kernel-sys` converts to/from
/// `arm64::EpollEvent` / `x86_64::EpollEvent`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

/// Internal snapshot view of a registered `epoll` interest entry.
pub(crate) struct EpollInterestSnapshot {
    pub fd: u32,
    pub file: Handle<FileDescription>,
    pub events: u32,
    pub data: u64,
    pub disabled: bool,
}

/// Outcome of [`EpollRegistry::epoll_wait`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EpollWaitOutcome {
    /// `count` events written into caller's output slice.
    Ready(usize),
    /// Deadline expired with zero ready events.
    TimedOut,
    /// Interrupted by an unblocked deliverable signal (`-EINTR`).
    InterruptedBySignal,
    /// Interrupted by a stop-the-world or task-stop request (restartable).
    InterruptedByStop,
}

impl EpollWaitOutcome {
    #[inline]
    pub const fn into_result(self) -> Result<usize, Errno> {
        match self {
            Self::Ready(n) => Ok(n),
            Self::TimedOut => Ok(0),
            Self::InterruptedBySignal => Err(Errno::EINTR),
            Self::InterruptedByStop => Err(Errno::ERESTARTNOINTR),
        }
    }
}

// ---------------------------------------------------------------------------
// Listener cleanup & readiness bridges for `AttrNotifier`-based files
// ---------------------------------------------------------------------------

pub(super) struct ListenerCleanup {
    pub(super) ops: Arc<dyn FileOps>,
    pub(super) file: Handle<FileDescription>,
    pub(super) kind: FileKind,
    pub(super) backend_id: u64,
    pub(super) backend_aux: u64,
    pub(super) token: u64,
}

impl ListenerCleanup {
    pub(super) fn unregister(&self, thread: &RegisteredThread) {
        let dummy_offset = AtomicU64::new(0);
        let ctx = FileOpContext {
            thread,
            file: self.file,
            kind: self.kind,
            flags: crate::abi::OpenFlags::RDONLY,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id: self.backend_id,
            backend_aux: self.backend_aux,
            offset: &dummy_offset,
            fs: None,
        };
        self.ops.unregister_waiter(&ctx, self.token);
    }
}

pub(super) struct TaskWakeBridge {
    pub(super) tasks: Arc<TaskTables>,
    pub(super) task: Handle<Task>,
}

impl ReadinessListener for TaskWakeBridge {
    fn on_ready(&self, _events: PollEvents) {
        let _ = self.tasks.wake_task(self.task);
    }
}

pub(super) struct EpollWakeBridge {
    pub(super) registry: Weak<EpollRegistry>,
    pub(super) epoll_id: u64,
    pub(super) key: u64,
}

impl ReadinessListener for EpollWakeBridge {
    fn on_ready(&self, events: PollEvents) {
        if let Some(reg) = self.registry.upgrade() {
            let thread = reg.tasks.quiescence().register();
            let mut deferred = DeferredList::new();
            reg.notify_interest(self.epoll_id, self.key, events, &thread, &mut deferred);
            if !deferred.is_empty() {
                reg.drain_deferred(&thread, &mut deferred);
            }
        }
    }
}

/// Pin `fh` for one readiness check through a registration, which holds a handle and no
/// pin. `false` when the registration is stale (the description is dead or gone). A full
/// poll pin field is momentary and is waited out; it never drops an event.
pub(super) fn pin_for_poll(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fh: Handle<FileDescription>,
) -> bool {
    loop {
        let outcome = {
            let pin = thread.pin();
            vfs.file_table().try_pin_poll(&pin, fh)
        };
        match outcome {
            PollPin::Pinned => return true,
            PollPin::Gone => return false,
            PollPin::Full => core::hint::spin_loop(),
        }
    }
}
