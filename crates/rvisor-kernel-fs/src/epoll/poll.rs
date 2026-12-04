//! POSIX `poll(2)` and `select(2)` readiness multiplexing with RAII wait-entry cleanup.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, Task, WaitEntry, WaitQueue};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{Deadline, WaitKind, WaitResult, WakeKind};

use crate::abi::PollEvents;
use crate::fd_table::FdTable;
use crate::file::PinnedFile;
use crate::ops::FileKind;
use crate::vfs::Vfs;

use super::{
    EPOLLERR, EPOLLHUP, EPOLLIN, EPOLLNVAL, EPOLLOUT, EPOLLPRI, ListenerCleanup, TaskWakeBridge,
};

/// Linux `struct pollfd` entry used by [`poll_fds`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct PollFd {
    pub fd: i32,
    pub events: u16,
    pub revents: u16,
}

/// Outcome of [`poll_fds`] / [`select_fds`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PollOutcome {
    /// `count` entries have non-zero `revents`.
    Ready(usize),
    /// Deadline expired with zero ready entries.
    TimedOut,
    /// Interrupted by an unblocked deliverable signal (`-EINTR`).
    InterruptedBySignal,
    /// Interrupted by a stop-the-world or task-stop request (restartable).
    InterruptedByStop,
}

impl PollOutcome {
    /// Convert into a syscall-style `Result<usize, Errno>` (`EINTR` on signal,
    /// `ERESTARTNOINTR` on stop-the-world).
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

struct PollWaitGuard<'a> {
    vfs: &'a Vfs,
    wq_entries: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)>,
    listeners: Vec<ListenerCleanup>,
    pinned_files: Vec<PinnedFile>,
    active: bool,
}

impl<'a> PollWaitGuard<'a> {
    fn new(vfs: &'a Vfs) -> Self {
        Self {
            vfs,
            wq_entries: Vec::new(),
            listeners: Vec::new(),
            pinned_files: Vec::new(),
            active: true,
        }
    }

    fn cleanup_with(&mut self, thread: &RegisteredThread) {
        if !self.active {
            return;
        }
        self.active = false;
        let wt = self.vfs.tasks().wait_table();
        for (q, e) in self.wq_entries.drain(..) {
            let _ = wt.detach(q, e, thread);
        }
        for l in self.listeners.drain(..) {
            l.unregister(thread);
        }
        for pf in self.pinned_files.drain(..) {
            self.vfs.unpin_file(thread, pf);
        }
    }
}

impl Drop for PollWaitGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let tmp = self.vfs.tasks().quiescence().register();
            self.cleanup_with(&tmp);
        }
    }
}

/// POSIX `poll(2)` helper across `entries`, registering `WaitQueue` entries on every
/// valid FD, checking immediate readiness, blocking in [`WaitKind::Interruptible`] up
/// to `deadline`, and unconditionally detaching all wait entries on exit (RAII cleanup).
pub fn poll_fds(
    vfs: &Vfs,
    fd_table: &FdTable,
    entries: &mut [PollFd],
    deadline: Option<Deadline>,
    owner: &PrivateOwner<Task>,
    thread: &mut RegisteredThread,
) -> Result<PollOutcome, Errno> {
    let tasks = vfs.tasks();
    let task = owner.handle();
    let caller = tasks
        .task_meta(thread, task)
        .map(|m| (task, m.thread_group));

    // Pin all valid FDs and map each `PollFd` slot to its pinned file handle (if valid).
    let mut guard = PollWaitGuard::new(vfs);
    let mut slot_files: Vec<Option<Handle<FileDescription>>> = Vec::with_capacity(entries.len());

    let mut initial_ready = 0usize;
    let always_mask = (PollEvents::ERR | PollEvents::HUP).bits() as u16;

    for entry in entries.iter_mut() {
        entry.revents = 0;
        if entry.fd < 0 {
            slot_files.push(None);
            continue;
        }
        match fd_table.get_and_pin(thread, vfs.file_table(), entry.fd as u32) {
            Ok(pf) => {
                let fh = pf.handle();
                guard.pinned_files.push(pf);
                slot_files.push(Some(fh));
                let raw = vfs
                    .epoll_registry()
                    .poll_file_readiness(vfs, thread, fh, 0, caller);
                let rev = (raw.bits() as u16) & (entry.events | always_mask);
                entry.revents = rev;
                if rev != 0 {
                    initial_ready += 1;
                }
            }
            Err(Errno::EBADF) => {
                slot_files.push(None);
                entry.revents = PollEvents::NVAL.bits() as u16;
                initial_ready += 1;
            }
            Err(e) => return Err(e),
        }
    }

    if initial_ready > 0 {
        guard.cleanup_with(thread);
        return Ok(PollOutcome::Ready(initial_ready));
    }

    if deadline.is_some_and(|dl| tasks.clock_rebase().is_expired(dl)) {
        guard.cleanup_with(thread);
        return Ok(PollOutcome::TimedOut);
    }

    // Attach wait entries across all unique polled file descriptions.
    let mut seen_queues: HashSet<Handle<WaitQueue>> = HashSet::new();
    let mut seen_listener_files: HashSet<Handle<FileDescription>> = HashSet::new();
    for fh in slot_files.iter().flatten().copied() {
        let mut wqs = Vec::new();
        let mut wq_err = None;
        let _ = vfs.with_pinned_file_ops(thread, fh, |ops, ctx| {
            if ctx.kind == FileKind::SIGNALFD {
                match vfs
                    .signalfd_store()
                    .wait_queue_for(ctx.backend_id, caller, thread)
                {
                    Ok(Some(wq)) => wqs.push(wq),
                    Ok(None) => {}
                    Err(e) => wq_err = Some(e),
                }
            } else {
                wqs = ops.wait_queues(ctx);
            }
            Ok(())
        });
        if let Some(e) = wq_err {
            return Err(e);
        }
        if !wqs.is_empty() {
            for q in wqs {
                if seen_queues.insert(q) {
                    let we = tasks
                        .wait_table()
                        .attach(q, WakeKind::Task { task }, 0, 0, thread)
                        .map_err(HostError::to_errno)?;
                    guard.wq_entries.push((q, we));
                }
            }
        } else if seen_listener_files.insert(fh) {
            // Fall back to `ReadinessListener` (e.g., `AttrNotifier` files).
            let mut reg_cleanup: Option<ListenerCleanup> = None;
            let _ = vfs.with_pinned_file_ops(thread, fh, |ops, ctx| {
                let bridge = Arc::new(TaskWakeBridge {
                    tasks: Arc::clone(tasks),
                    task,
                });
                if let Ok(token) = ops.register_waiter(ctx, bridge)
                    && let Some(ops_arc) = vfs.ops_registry().get(ctx.kind)
                {
                    reg_cleanup = Some(ListenerCleanup {
                        ops: ops_arc,
                        file: fh,
                        kind: ctx.kind,
                        backend_id: ctx.backend_id,
                        backend_aux: ctx.backend_aux,
                        token,
                    });
                }
                Ok(())
            });
            if let Some(c) = reg_cleanup {
                guard.listeners.push(c);
            }
        }
    }

    let mut expired = false;
    let outcome = loop {
        let ticket = tasks.prepare_wait(task);
        let mut ready_count = 0usize;
        for (entry, fh_opt) in entries.iter_mut().zip(slot_files.iter()) {
            entry.revents = 0;
            if entry.fd < 0 {
                continue;
            }
            if let Some(fh) = *fh_opt {
                let raw = vfs
                    .epoll_registry()
                    .poll_file_readiness(vfs, thread, fh, 0, caller);
                let rev = (raw.bits() as u16) & (entry.events | always_mask);
                entry.revents = rev;
                if rev != 0 {
                    ready_count += 1;
                }
            } else {
                entry.revents = PollEvents::NVAL.bits() as u16;
                ready_count += 1;
            }
        }
        if ready_count > 0 {
            break PollOutcome::Ready(ready_count);
        }
        // One scan runs after the deadline, so readiness that raced with expiry is reported.
        // After it only the signal and stop check is left, made by a wait that no wake-up
        // ends: wake-ups that change nothing cannot carry the call further.
        let waited = match deadline {
            Some(dl) if expired => {
                tasks.wait_for_deadline(owner, thread, WaitKind::Interruptible, dl)
            }
            _ => tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, deadline),
        };
        match waited {
            WaitResult::TimedOut if expired => break PollOutcome::TimedOut,
            WaitResult::TimedOut => expired = true,
            WaitResult::Woken => {
                expired = deadline.is_some_and(|dl| tasks.clock_rebase().is_expired(dl));
            }
            WaitResult::InterruptedBySignal => break PollOutcome::InterruptedBySignal,
            WaitResult::InterruptedByStop => break PollOutcome::InterruptedByStop,
        }
    };

    guard.cleanup_with(thread);
    Ok(outcome)
}

/// Output sets returned by [`select_fds`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SelectReady {
    pub read_fds: Vec<u32>,
    pub write_fds: Vec<u32>,
    pub except_fds: Vec<u32>,
    pub outcome: Option<PollOutcome>,
}

/// POSIX `select(2)` / `pselect6(2)` convenience helper layered on [`poll_fds`].
///
/// Validates all requested FDs upfront (returning `EBADF` if any FD is closed, matching
/// Linux `select(2)` semantics).
#[allow(clippy::too_many_arguments)]
pub fn select_fds(
    vfs: &Vfs,
    fd_table: &FdTable,
    read_fds: &[u32],
    write_fds: &[u32],
    except_fds: &[u32],
    deadline: Option<Deadline>,
    owner: &PrivateOwner<Task>,
    thread: &mut RegisteredThread,
) -> Result<SelectReady, Errno> {
    let mut fd_masks: HashMap<u32, u16> = HashMap::new();
    for &fd in read_fds {
        *fd_masks.entry(fd).or_insert(0) |= PollEvents::IN.bits() as u16;
    }
    for &fd in write_fds {
        *fd_masks.entry(fd).or_insert(0) |= PollEvents::OUT.bits() as u16;
    }
    for &fd in except_fds {
        *fd_masks.entry(fd).or_insert(0) |= PollEvents::PRI.bits() as u16;
    }

    let mut entries: Vec<PollFd> = Vec::with_capacity(fd_masks.len());
    for (&fd, &events) in &fd_masks {
        // Linux `select` returns `EBADF` immediately if any fd in the sets is closed.
        let pf = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
        vfs.unpin_file(thread, pf);
        entries.push(PollFd {
            fd: fd as i32,
            events,
            revents: 0,
        });
    }

    let outcome = poll_fds(vfs, fd_table, &mut entries, deadline, owner, thread)?;
    let mut out = SelectReady {
        read_fds: Vec::new(),
        write_fds: Vec::new(),
        except_fds: Vec::new(),
        outcome: Some(outcome),
    };

    if matches!(outcome, PollOutcome::Ready(_)) {
        let rset: HashSet<u32> = read_fds.iter().copied().collect();
        let wset: HashSet<u32> = write_fds.iter().copied().collect();
        let xset: HashSet<u32> = except_fds.iter().copied().collect();
        for e in &entries {
            let fd = e.fd as u32;
            let rev = e.revents as u32;
            if (rev & EPOLLNVAL) != 0 {
                return Err(Errno::EBADF);
            }
            if rset.contains(&fd) && (rev & (EPOLLIN | EPOLLHUP | EPOLLERR)) != 0 {
                out.read_fds.push(fd);
            }
            if wset.contains(&fd) && (rev & (EPOLLOUT | EPOLLHUP | EPOLLERR)) != 0 {
                out.write_fds.push(fd);
            }
            if xset.contains(&fd) && (rev & EPOLLPRI) != 0 {
                out.except_fds.push(fd);
            }
        }
        out.read_fds.sort_unstable();
        out.write_fds.sort_unstable();
        out.except_fds.sort_unstable();
    }
    Ok(out)
}
