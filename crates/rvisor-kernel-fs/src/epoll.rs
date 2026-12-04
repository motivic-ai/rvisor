//! Linux readiness multiplexing: `poll(2)` / `select(2)` and `epoll(7)` (`epoll_create1`,
//! `epoll_ctl`, `epoll_wait`) locked at [`LockLevel::EpollReady`] (130).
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

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock, Weak};

pub use rvisor_kernel_abi::epoll::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLERR, EPOLLET, EPOLLEXCLUSIVE,
    EPOLLHUP, EPOLLIN, EPOLLMSG, EPOLLNVAL, EPOLLONESHOT, EPOLLOUT, EPOLLPRI, EPOLLRDBAND,
    EPOLLRDHUP, EPOLLRDNORM, EPOLLWAKEUP, EPOLLWRBAND, EPOLLWRNORM,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{FileDescription, Task, ThreadGroup, WaitEntry, WaitQueue};
use rvisor_kernel_table::{
    DeferredList, GlobalLock, Handle, PrivateOwner, RegisteredThread, held_lock_count,
};
use rvisor_kernel_task::{
    Deadline, DeferredAction, EpollWakeDrainer, TaskTables, WaitKind, WaitResult, WakeKind,
};

use crate::abi::{PollEvents, Stat};
use crate::fd_table::FdTable;
use crate::file::{FileReleaseHook, PinnedFile, PollPin};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps, ReadinessListener};
use crate::pipe::TaskWaitGuard;
use crate::vfs::Vfs;

/// Maximum permitted nested epoll-in-epoll chain depth (`depth > 5` returns `ELOOP`).
pub const MAX_EPOLL_NESTING_DEPTH: usize = 5;

/// Maximum deferred-drain propagation hops (safely above `MAX_EPOLL_NESTING_DEPTH`).
const MAX_DEFERRED_HOPS: usize = 16;

/// Architecture-neutral epoll event payload (`rvisor-kernel-sys` converts to/from
/// `arm64::EpollEvent` / `x86_64::EpollEvent`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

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

struct ListenerCleanup {
    ops: Arc<dyn FileOps>,
    file: Handle<FileDescription>,
    kind: FileKind,
    backend_id: u64,
    backend_aux: u64,
    token: u64,
}

impl ListenerCleanup {
    fn unregister(&self, thread: &RegisteredThread) {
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

struct TaskWakeBridge {
    tasks: Arc<TaskTables>,
    task: Handle<Task>,
}

impl ReadinessListener for TaskWakeBridge {
    fn on_ready(&self, _events: PollEvents) {
        let _ = self.tasks.wake_task(self.task);
    }
}

struct EpollWakeBridge {
    registry: Weak<EpollRegistry>,
    epoll_id: u64,
    key: u64,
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

// ---------------------------------------------------------------------------
// `poll` / `select` helpers with RAII wait-entry cleanup
// ---------------------------------------------------------------------------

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
                        .map_err(host_to_errno)?;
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

// ---------------------------------------------------------------------------
// Epoll nesting graph (cycle & depth > 5 detection)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct EpollGraph {
    /// `parent_ep -> (child_ep -> reference count)`.
    children: HashMap<u64, HashMap<u64, usize>>,
    /// `child_ep -> (parent_ep -> reference count)`.
    parents: HashMap<u64, HashMap<u64, usize>>,
}

/// Pin `fh` for one readiness check through a registration, which holds a handle and no
/// pin. `false` when the registration is stale (the description is dead or gone). A full
/// poll pin field is momentary and is waited out; it never drops an event.
fn pin_for_poll(vfs: &Vfs, thread: &RegisteredThread, fh: Handle<FileDescription>) -> bool {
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

impl EpollGraph {
    fn try_add_edge(&mut self, parent: u64, child: u64) -> Result<(), Errno> {
        if parent == child {
            return Err(Errno::EINVAL);
        }
        // Check if edge already exists (multiple FDs to the same child epoll).
        if let Some(cnt) = self
            .children
            .get(&parent)
            .and_then(|m| m.get(&child))
            .copied()
            && cnt > 0
        {
            *self
                .children
                .entry(parent)
                .or_default()
                .entry(child)
                .or_insert(0) += 1;
            *self
                .parents
                .entry(child)
                .or_default()
                .entry(parent)
                .or_insert(0) += 1;
            return Ok(());
        }

        // Cycle detection: is `parent` reachable from `child` via `children`?
        if self.can_reach(child, parent) {
            return Err(Errno::ELOOP);
        }

        // Depth check: longest path ending at `parent` + 1 + longest path starting at `child`.
        let up = self.max_depth_up(parent, 0);
        let down = self.max_depth_down(child, 0);
        if up + 1 + down > MAX_EPOLL_NESTING_DEPTH {
            return Err(Errno::ELOOP);
        }

        *self
            .children
            .entry(parent)
            .or_default()
            .entry(child)
            .or_insert(0) += 1;
        *self
            .parents
            .entry(child)
            .or_default()
            .entry(parent)
            .or_insert(0) += 1;
        Ok(())
    }

    fn remove_edge(&mut self, parent: u64, child: u64) {
        if let Some(m) = self.children.get_mut(&parent) {
            if let Some(c) = m.get_mut(&child) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    m.remove(&child);
                }
            }
            if m.is_empty() {
                self.children.remove(&parent);
            }
        }
        if let Some(m) = self.parents.get_mut(&child) {
            if let Some(c) = m.get_mut(&parent) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    m.remove(&parent);
                }
            }
            if m.is_empty() {
                self.parents.remove(&child);
            }
        }
    }

    fn remove_node(&mut self, ep_id: u64) {
        if let Some(kids) = self.children.remove(&ep_id) {
            for child in kids.keys() {
                if let Some(pm) = self.parents.get_mut(child) {
                    pm.remove(&ep_id);
                    if pm.is_empty() {
                        self.parents.remove(child);
                    }
                }
            }
        }
        if let Some(pars) = self.parents.remove(&ep_id) {
            for parent in pars.keys() {
                if let Some(cm) = self.children.get_mut(parent) {
                    cm.remove(&ep_id);
                    if cm.is_empty() {
                        self.children.remove(parent);
                    }
                }
            }
        }
    }

    fn can_reach(&self, start: u64, goal: u64) -> bool {
        let mut visited = HashSet::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            if node == goal {
                return true;
            }
            if !visited.insert(node) {
                continue;
            }
            if let Some(kids) = self.children.get(&node) {
                for (&next, &cnt) in kids {
                    if cnt > 0 && !visited.contains(&next) {
                        stack.push(next);
                    }
                }
            }
        }
        false
    }

    fn max_depth_down(&self, node: u64, cur: usize) -> usize {
        if cur > MAX_EPOLL_NESTING_DEPTH + 1 {
            return cur;
        }
        let mut best = cur;
        if let Some(kids) = self.children.get(&node) {
            for (&next, &cnt) in kids {
                if cnt > 0 {
                    best = best.max(self.max_depth_down(next, cur + 1));
                }
            }
        }
        best
    }

    fn max_depth_up(&self, node: u64, cur: usize) -> usize {
        if cur > MAX_EPOLL_NESTING_DEPTH + 1 {
            return cur;
        }
        let mut best = cur;
        if let Some(pars) = self.parents.get(&node) {
            for (&prev, &cnt) in pars {
                if cnt > 0 {
                    best = best.max(self.max_depth_up(prev, cur + 1));
                }
            }
        }
        best
    }
}

// ---------------------------------------------------------------------------
// Core `EpollInstance` & `EpollRegistry`
// ---------------------------------------------------------------------------

struct EpollInterest {
    fd: u32,
    file: Handle<FileDescription>,
    target_epoll_id: Option<u64>,
    events: u32,
    data: u64,
    disabled: bool,
    in_ready: bool,
    notify_gen: u64,
    wq_entries: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)>,
    listener: Option<ListenerCleanup>,
}

struct EpollInner {
    by_key: HashMap<u64, EpollInterest>,
    by_fd_file: HashMap<(u32, Handle<FileDescription>), u64>,
    ready_queue: VecDeque<u64>,
}

struct EpollInstance {
    id: u64,
    lock: GlobalLock,
    inner: Mutex<EpollInner>,
    wq: Handle<WaitQueue>,
    last_sandbox_epoch: AtomicU64,
}

impl EpollInstance {
    fn new(id: u64, wq: Handle<WaitQueue>, initial_epoch: u64) -> Self {
        Self {
            id,
            lock: GlobalLock::new(LockLevel::EpollReady),
            inner: Mutex::new(EpollInner {
                by_key: HashMap::new(),
                by_fd_file: HashMap::new(),
                ready_queue: VecDeque::new(),
            }),
            wq,
            last_sandbox_epoch: AtomicU64::new(initial_epoch),
        }
    }
}

type FileWatchMap = HashMap<Handle<FileDescription>, Vec<(u64, u64)>>;

/// Sandbox-wide `epoll` registry implementing [`FileOps`] for [`FileKind::EPOLL`] and
/// [`FileReleaseHook`] for automatic cleanup of closed monitored file descriptions.
pub struct EpollRegistry {
    next_epoll_id: AtomicU64,
    next_interest_key: AtomicU64,
    instances: RwLock<HashMap<u64, Arc<EpollInstance>>>,
    /// Reverse index: monitored `Handle<FileDescription>` -> list of `(epoll_id, key)`
    /// for automatic removal when the monitored `FileDescription` is finally released.
    file_watches: Mutex<FileWatchMap>,
    graph: Mutex<EpollGraph>,
    tasks: Arc<TaskTables>,
}

impl EpollRegistry {
    pub fn new(tasks: Arc<TaskTables>) -> Arc<Self> {
        Arc::new(Self {
            next_epoll_id: AtomicU64::new(1),
            next_interest_key: AtomicU64::new(1),
            instances: RwLock::new(HashMap::new()),
            file_watches: Mutex::new(HashMap::new()),
            graph: Mutex::new(EpollGraph::default()),
            tasks,
        })
    }

    /// Validate `epoll_create1` flags (`0` or `EPOLL_CLOEXEC`).
    #[inline]
    pub fn validate_create_flags(flags: u32) -> Result<(), Errno> {
        if (flags & !EPOLL_CLOEXEC) != 0 {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Create a fresh epoll instance and return its `epoll_id` (stored in `FileDescMeta::backend_id`).
    pub fn create(&self, thread: &RegisteredThread) -> Result<u64, Errno> {
        let wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(host_to_errno)?;
        let epoch = self.tasks.wait_table().sandbox_epoch();
        let id = self.next_epoll_id.fetch_add(1, Ordering::Relaxed);
        let inst = Arc::new(EpollInstance::new(id, wq, epoch));
        self.instances.write().unwrap().insert(id, inst);
        Ok(id)
    }

    #[inline]
    fn get(&self, id: u64) -> Option<Arc<EpollInstance>> {
        self.instances.read().unwrap().get(&id).cloned()
    }

    /// Number of currently live epoll instances (for diagnostics / leak tests).
    #[inline]
    pub fn active_instance_count(&self) -> usize {
        self.instances.read().unwrap().len()
    }

    /// Number of registered interest entries on `epoll_id` (for diagnostics / tests).
    pub fn interest_count(&self, epoll_id: u64) -> usize {
        let Some(ep) = self.get(epoll_id) else {
            return 0;
        };
        let _guard = ep.lock.read();
        ep.inner.lock().unwrap().by_key.len()
    }

    /// Drain all deferred `EpollWake` actions from `deferred` strictly outside all locks
    /// (`held_lock_count() == 0`), propagating nested epoll-in-epoll wakeups cleanly.
    pub fn drain_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList) -> usize {
        assert_eq!(
            held_lock_count(),
            0,
            "EpollRegistry::drain_deferred must be called with zero kernel locks held (holding {})",
            held_lock_count()
        );
        let mut total = 0usize;
        let mut hops = 0usize;
        while !deferred.is_empty() && hops < MAX_DEFERRED_HOPS {
            let mut next_deferred = DeferredList::new();
            total += self
                .tasks
                .wait_table()
                .drain_deferred(deferred, thread, |action| {
                    if let DeferredAction::EpollWake {
                        target,
                        key,
                        events,
                        ..
                    } = action
                    {
                        self.notify_interest(
                            target,
                            key,
                            PollEvents(events),
                            thread,
                            &mut next_deferred,
                        );
                    }
                });
            *deferred = next_deferred;
            hops += 1;
        }
        // Drain any residual items beyond hop limit to avoid leaking pool entries.
        if !deferred.is_empty() {
            let _ = self
                .tasks
                .wait_table()
                .drain_deferred(deferred, thread, |_| {});
        }
        total
    }

    /// Mark interest `(epoll_id, key)` ready under `LockLevel::EpollReady (130)` and
    /// notify this epoll's own `WaitQueue (150)` (deferring any parent epoll wakeups
    /// onto `next_deferred`).
    pub fn notify_interest(
        &self,
        epoll_id: u64,
        key: u64,
        events: PollEvents,
        thread: &RegisteredThread,
        next_deferred: &mut DeferredList,
    ) {
        let Some(ep) = self.get(epoll_id) else {
            return;
        };
        let _guard = ep.lock.write();
        let mut inner = ep.inner.lock().unwrap();
        let Some(item) = inner.by_key.get_mut(&key) else {
            return;
        };
        if item.disabled {
            return;
        }
        let events = events.with_norm_aliases();
        let mask = item.events | EPOLLERR | EPOLLHUP;
        if events.bits() != 0 && (events.bits() & mask) == 0 {
            return;
        }
        item.notify_gen = item.notify_gen.wrapping_add(1);
        if !item.in_ready {
            item.in_ready = true;
            inner.ready_queue.push_back(key);
        }
        let _ = self.tasks.wait_table().notify(
            ep.wq,
            (PollEvents::IN | PollEvents::RDNORM).bits(),
            thread,
            next_deferred,
        );
    }

    /// Poll a pinned `FileDescription` safely outside `EpollReady`, returning the
    /// backend's raw [`FileOps::poll_readiness`] mask without synthesizing `RDNORM`/`WRNORM`
    /// aliases (used by `Vfs::poll_readiness`).
    pub(crate) fn poll_file_readiness_raw(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        let mut child_epoll_id = None;
        let mut basic_mask = PollEvents::EMPTY;
        let ok = vfs.with_pinned_file_ops(thread, file, |ops, ctx| {
            if let Some(ep_id) = ops.epoll_instance_id(ctx) {
                child_epoll_id = Some(ep_id);
            } else if ctx.kind == FileKind::SIGNALFD {
                basic_mask = vfs
                    .signalfd_store()
                    .poll_readiness_for(ctx.backend_id, caller);
            } else {
                basic_mask = ops.poll_readiness(ctx);
            }
            Ok(())
        });
        if ok.is_err() {
            return PollEvents::NVAL;
        }
        let Some(ep_id) = child_epoll_id else {
            return basic_mask;
        };
        if depth > MAX_EPOLL_NESTING_DEPTH {
            return PollEvents::EMPTY;
        }
        self.poll_nested_epoll_readiness(vfs, thread, ep_id, depth, caller)
    }

    /// Poll a pinned `FileDescription` safely outside `EpollReady`, handling nested
    /// epoll instances accurately up to [`MAX_EPOLL_NESTING_DEPTH`] and normalizing
    /// `POLLIN -> POLLRDNORM` / `POLLOUT -> POLLWRNORM` at `poll`/`select`/`epoll`
    /// delivery boundaries.
    pub(crate) fn poll_file_readiness(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        self.poll_file_readiness_raw(vfs, thread, file, depth, caller)
            .with_norm_aliases()
    }

    fn poll_nested_epoll_readiness(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        ep_id: u64,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        let Some(ep) = self.get(ep_id) else {
            return PollEvents::NVAL;
        };
        // Check clone rescan on nested epoll too!
        let cur_epoch = self.tasks.wait_table().sandbox_epoch();
        if ep.last_sandbox_epoch.load(Ordering::Acquire) != cur_epoch {
            self.rescan_all_interests(vfs, &ep, cur_epoch, thread, depth + 1, caller);
        }

        // Snapshot candidate ready entries under `EpollReady (130)` then drop lock!
        let candidates: Vec<(u64, Handle<FileDescription>, u32, u64)> = {
            let _guard = ep.lock.read();
            let inner = ep.inner.lock().unwrap();
            inner
                .ready_queue
                .iter()
                .filter_map(|&k| {
                    let it = inner.by_key.get(&k)?;
                    if it.disabled {
                        return None;
                    }
                    Some((k, it.file, it.events, it.notify_gen))
                })
                .collect()
        };

        if candidates.is_empty() {
            return PollEvents::EMPTY;
        }

        // Verify outside ALL locks whether any candidate is actually ready right now.
        let mut stale_keys: Vec<(u64, u64)> = Vec::new();
        for (key, fh, mask, snapped_gen) in candidates {
            if !pin_for_poll(vfs, thread, fh) {
                stale_keys.push((key, snapped_gen));
                continue;
            }
            let rev = self.poll_file_readiness(vfs, thread, fh, depth + 1, caller);
            vfs.unpin_file_poll(thread, fh);
            if (rev.bits() & (mask | EPOLLERR | EPOLLHUP)) != 0 {
                return PollEvents::IN | PollEvents::RDNORM;
            }
            stale_keys.push((key, snapped_gen));
        }

        // Prune candidates that were verified unready (unless concurrently re-notified).
        {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let mut to_remove = HashSet::new();
            for (key, snapped_gen) in stale_keys {
                if let Some(it) = inner.by_key.get_mut(&key)
                    && it.notify_gen == snapped_gen
                    && it.in_ready
                {
                    it.in_ready = false;
                    to_remove.insert(key);
                }
            }
            if !to_remove.is_empty() {
                inner.ready_queue.retain(|k| !to_remove.contains(k));
            }
        }

        PollEvents::EMPTY
    }

    /// Perform an `epoll_ctl(epfd, op, fd, event)` operation (`EPOLL_CTL_ADD`,
    /// `EPOLL_CTL_MOD`, `EPOLL_CTL_DEL`).
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_ctl(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
    ) -> Result<(), Errno> {
        self.epoll_ctl_with_caller(vfs, thread, fd_table, epfd, op, fd, event, None)
    }

    /// Perform an `epoll_ctl(epfd, op, fd, event)` operation with an optional calling
    /// `(task, thread_group)` context for task-relative descriptors (`signalfd`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn epoll_ctl_with_caller(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> Result<(), Errno> {
        let ep_pinned = fd_table.get_and_pin(thread, vfs.file_table(), epfd)?;
        let res = (|| {
            let target_pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
            let target_res = (|| {
                let target_file = target_pinned.handle();
                // Linux `do_epoll_ctl()` checks target epoll support (`EPERM`) BEFORE
                // checking whether `epfd` is actually an epoll instance (`EINVAL`) or
                // whether `op` is valid (`EINVAL`).
                let mut supports = false;
                let mut target_ep_id = None;
                vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
                    supports = ops.supports_epoll(ctx);
                    target_ep_id = ops.epoll_instance_id(ctx);
                    Ok(())
                })?;
                if !supports {
                    return Err(Errno::EPERM);
                }

                let ep_id = {
                    let mut found = None;
                    vfs.with_pinned_file_ops(thread, ep_pinned.handle(), |ops, ctx| {
                        found = ops.epoll_instance_id(ctx);
                        Ok(())
                    })?;
                    found.ok_or(Errno::EINVAL)?
                };
                let ep = self.get(ep_id).ok_or(Errno::EBADF)?;

                if target_file == ep_pinned.handle() || target_ep_id == Some(ep_id) {
                    return Err(Errno::EINVAL);
                }

                // Linux `EPOLLEXCLUSIVE_OK_BITS`: only these bits may be combined
                // with `EPOLLEXCLUSIVE` in `EPOLL_CTL_ADD`.
                const EPOLLEXCLUSIVE_OK_BITS: u32 = EPOLLIN
                    | EPOLLOUT
                    | EPOLLERR
                    | EPOLLHUP
                    | EPOLLWAKEUP
                    | EPOLLET
                    | EPOLLEXCLUSIVE;

                match op {
                    EPOLL_CTL_ADD => {
                        let ev = event.ok_or(Errno::EINVAL)?;
                        if (ev.events & EPOLLEXCLUSIVE) != 0
                            && ((ev.events & !EPOLLEXCLUSIVE_OK_BITS) != 0
                                || target_ep_id.is_some())
                        {
                            return Err(Errno::EINVAL);
                        }
                        self.ctl_add(vfs, thread, &ep, fd, target_file, target_ep_id, ev, caller)
                    }
                    EPOLL_CTL_MOD => {
                        let ev = event.ok_or(Errno::EINVAL)?;
                        if (ev.events & EPOLLEXCLUSIVE) != 0 {
                            return Err(Errno::EINVAL);
                        }
                        self.ctl_mod(vfs, thread, &ep, fd, target_file, ev, caller)
                    }
                    EPOLL_CTL_DEL => self.ctl_del(thread, &ep, fd, target_file),
                    _ => Err(Errno::EINVAL),
                }
            })();
            vfs.unpin_file(thread, target_pinned);
            target_res
        })();
        vfs.unpin_file(thread, ep_pinned);
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn ctl_add(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        ep: &Arc<EpollInstance>,
        fd: u32,
        target_file: Handle<FileDescription>,
        target_epoll_id: Option<u64>,
        ev: EpollEvent,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> Result<(), Errno> {
        // 1. Validate cycle / nesting depth BEFORE mutating epoll state.
        if let Some(child_ep) = target_epoll_id {
            self.graph.lock().unwrap().try_add_edge(ep.id, child_ep)?;
        }

        // 2. Reserve interest entry under `EpollReady (130)`.
        let key = self.next_interest_key.fetch_add(1, Ordering::Relaxed);
        let inserted = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let std::collections::hash_map::Entry::Vacant(e) =
                inner.by_fd_file.entry((fd, target_file))
            {
                e.insert(key);
                inner.by_key.insert(
                    key,
                    EpollInterest {
                        fd,
                        file: target_file,
                        target_epoll_id,
                        events: ev.events,
                        data: ev.data,
                        disabled: false,
                        in_ready: false,
                        notify_gen: 0,
                        wq_entries: Vec::new(),
                        listener: None,
                    },
                );
                true
            } else {
                false
            }
        };
        if !inserted {
            if let Some(child_ep) = target_epoll_id {
                self.graph.lock().unwrap().remove_edge(ep.id, child_ep);
            }
            return Err(Errno::EEXIST);
        }

        // Register reverse watch for auto-removal on `FileDescription` release.
        self.file_watches
            .lock()
            .unwrap()
            .entry(target_file)
            .or_default()
            .push((ep.id, key));

        // 3. Attach to target's wait queues (or `ReadinessListener`) strictly OUTSIDE `EpollReady`!
        let mut wqs = Vec::new();
        let mut wq_err = None;
        let _ = vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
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
            self.rollback_interest(ep, fd, target_file, key, target_epoll_id);
            return Err(e);
        }

        let mut attached_wq: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)> = Vec::new();
        let mut attached_listener: Option<ListenerCleanup> = None;

        if !wqs.is_empty() {
            for q in wqs {
                match self.tasks.wait_table().attach(
                    q,
                    WakeKind::Epoll { target: ep.id, key },
                    0,
                    0,
                    thread,
                ) {
                    Ok(we) => attached_wq.push((q, we)),
                    Err(e) => {
                        for (oq, oe) in attached_wq {
                            let _ = self.tasks.wait_table().detach(oq, oe, thread);
                        }
                        self.rollback_interest(ep, fd, target_file, key, target_epoll_id);
                        return Err(host_to_errno(e));
                    }
                }
            }
        } else {
            let mut reg_err = None;
            let _ = vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
                let bridge = Arc::new(EpollWakeBridge {
                    registry: Arc::downgrade(self),
                    epoll_id: ep.id,
                    key,
                });
                match ops.register_waiter(ctx, bridge) {
                    Ok(token) => {
                        if let Some(ops_arc) = vfs.ops_registry().get(ctx.kind) {
                            attached_listener = Some(ListenerCleanup {
                                ops: ops_arc,
                                file: target_file,
                                kind: ctx.kind,
                                backend_id: ctx.backend_id,
                                backend_aux: ctx.backend_aux,
                                token,
                            });
                        }
                    }
                    Err(e) => reg_err = Some(e),
                }
                Ok(())
            });
            if let Some(e) = reg_err {
                self.rollback_interest(ep, fd, target_file, key, target_epoll_id);
                return Err(e);
            }
        }

        // 4. Check initial readiness strictly OUTSIDE `EpollReady (130)`!
        let initial = self.poll_file_readiness(vfs, thread, target_file, 0, caller);

        // 5. Commit attachments and initial readiness under `EpollReady (130)`.
        let mut deferred = DeferredList::new();
        let mut orphan_wq = Vec::new();
        let mut orphan_listener = None;
        let mut orphaned = false;
        {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let Some(item) = inner.by_key.get_mut(&key) {
                item.wq_entries = attached_wq;
                item.listener = attached_listener;
                let mask = item.events | EPOLLERR | EPOLLHUP;
                if !item.disabled && (initial.bits() & mask) != 0 {
                    item.notify_gen = item.notify_gen.wrapping_add(1);
                    if !item.in_ready {
                        item.in_ready = true;
                        inner.ready_queue.push_back(key);
                    }
                    let _ = self.tasks.wait_table().notify(
                        ep.wq,
                        (PollEvents::IN | PollEvents::RDNORM).bits(),
                        thread,
                        &mut deferred,
                    );
                }
            } else {
                // Concurrently deleted before we committed attachments.
                orphaned = true;
                orphan_wq = attached_wq;
                orphan_listener = attached_listener;
            }
        }

        if orphaned {
            self.remove_file_watch(target_file, ep.id, key);
        }
        for (q, e) in orphan_wq {
            let _ = self.tasks.wait_table().detach(q, e, thread);
        }
        if let Some(l) = orphan_listener {
            l.unregister(thread);
        }
        if !deferred.is_empty() {
            self.drain_deferred(thread, &mut deferred);
        }
        Ok(())
    }

    fn rollback_interest(
        &self,
        ep: &EpollInstance,
        fd: u32,
        file: Handle<FileDescription>,
        key: u64,
        target_epoll_id: Option<u64>,
    ) {
        let removed_key = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if inner.by_fd_file.get(&(fd, file)) == Some(&key) {
                inner.by_fd_file.remove(&(fd, file));
            }
            inner.ready_queue.retain(|&k| k != key);
            inner.by_key.remove(&key).is_some()
        };
        self.remove_file_watch(file, ep.id, key);
        if removed_key && let Some(child_ep) = target_epoll_id {
            self.graph.lock().unwrap().remove_edge(ep.id, child_ep);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ctl_mod(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        ep: &Arc<EpollInstance>,
        fd: u32,
        target_file: Handle<FileDescription>,
        ev: EpollEvent,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> Result<(), Errno> {
        let key = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let Some(&k) = inner.by_fd_file.get(&(fd, target_file)) else {
                return Err(Errno::ENOENT);
            };
            if let Some(item) = inner.by_key.get_mut(&k) {
                if (item.events & EPOLLEXCLUSIVE) != 0 {
                    return Err(Errno::EINVAL);
                }
                item.events = ev.events;
                item.data = ev.data;
                item.disabled = false; // Re-arms `EPOLLONESHOT`!
            }
            k
        };

        // Re-check readiness OUTSIDE `EpollReady (130)`.
        let cur = self.poll_file_readiness(vfs, thread, target_file, 0, caller);

        let mut deferred = DeferredList::new();
        {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let Some(item) = inner.by_key.get_mut(&key) {
                let mask = item.events | EPOLLERR | EPOLLHUP;
                if !item.disabled && (cur.bits() & mask) != 0 {
                    item.notify_gen = item.notify_gen.wrapping_add(1);
                    if !item.in_ready {
                        item.in_ready = true;
                        inner.ready_queue.push_back(key);
                    }
                    let _ = self.tasks.wait_table().notify(
                        ep.wq,
                        (PollEvents::IN | PollEvents::RDNORM).bits(),
                        thread,
                        &mut deferred,
                    );
                }
            }
        }
        if !deferred.is_empty() {
            self.drain_deferred(thread, &mut deferred);
        }
        Ok(())
    }

    fn ctl_del(
        &self,
        thread: &RegisteredThread,
        ep: &Arc<EpollInstance>,
        fd: u32,
        target_file: Handle<FileDescription>,
    ) -> Result<(), Errno> {
        let (key, removed) = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let Some(k) = inner.by_fd_file.remove(&(fd, target_file)) else {
                return Err(Errno::ENOENT);
            };
            let item = inner.by_key.remove(&k);
            inner.ready_queue.retain(|&rk| rk != k);
            (k, item)
        };

        self.remove_file_watch(target_file, ep.id, key);
        if let Some(item) = removed {
            if let Some(child_ep) = item.target_epoll_id {
                self.graph.lock().unwrap().remove_edge(ep.id, child_ep);
            }
            for (q, e) in item.wq_entries {
                let _ = self.tasks.wait_table().detach(q, e, thread);
            }
            if let Some(l) = item.listener {
                l.unregister(thread);
            }
        }
        Ok(())
    }

    /// Wait for ready events on `epfd`, supporting level-triggered, edge-triggered (`EPOLLET`),
    /// `EPOLLONESHOT`, unconditional `EPOLLERR | EPOLLHUP`, `WaitKind::Interruptible` signal/stop
    /// wakeups, and M3 clone `sandbox_epoch` full rescan (Hazard A:F9.3).
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_wait(
        &self,
        vfs: &Vfs,
        fd_table: &FdTable,
        epfd: u32,
        out: &mut [EpollEvent],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<EpollWaitOutcome, Errno> {
        if out.is_empty() {
            return Err(Errno::EINVAL);
        }

        let ep_pinned = fd_table.get_and_pin(thread, vfs.file_table(), epfd)?;
        let ep = {
            let mut found = None;
            let lookup_res = vfs.with_pinned_file_ops(thread, ep_pinned.handle(), |ops, ctx| {
                found = ops.epoll_instance_id(ctx);
                Ok(())
            });
            match lookup_res.and_then(|()| found.ok_or(Errno::EINVAL)) {
                Ok(id) => match self.get(id) {
                    Some(inst) => inst,
                    None => {
                        vfs.unpin_file(thread, ep_pinned);
                        return Err(Errno::EBADF);
                    }
                },
                Err(e) => {
                    vfs.unpin_file(thread, ep_pinned);
                    return Err(e);
                }
            }
        };

        let res = self.epoll_wait_instance(vfs, &ep, out, deadline, owner, thread);
        vfs.unpin_file(thread, ep_pinned);
        res
    }

    fn epoll_wait_instance(
        &self,
        vfs: &Vfs,
        ep: &Arc<EpollInstance>,
        out: &mut [EpollEvent],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<EpollWaitOutcome, Errno> {
        let task = owner.handle();
        let caller = self
            .tasks
            .task_meta(thread, task)
            .map(|m| (task, m.thread_group));
        let mut attached_guard: Option<TaskWaitGuard<'_>> = None;
        let mut timed_out = false;

        let outcome = loop {
            // Step A: M3 clone `sandbox_epoch` rescan (Hazard A:F9.3).
            let cur_epoch = self.tasks.wait_table().sandbox_epoch();
            if ep.last_sandbox_epoch.load(Ordering::Acquire) != cur_epoch {
                self.rescan_all_interests(vfs, ep, cur_epoch, thread, 0, caller);
            }

            // Step B: Drain ready candidates under `EpollReady (130)`, poll OUTSIDE locks, commit!
            let (delivered, more_ready) = self.harvest_ready_events(vfs, ep, out, thread, caller);
            if delivered > 0 {
                break EpollWaitOutcome::Ready(delivered);
            }
            if more_ready {
                continue;
            }

            if timed_out || deadline.is_some_and(|dl| self.tasks.clock_rebase().is_expired(dl)) {
                break EpollWaitOutcome::TimedOut;
            }

            // Step C: Attach to `ep.wq` once and sleep in `WaitKind::Interruptible`.
            if attached_guard.is_none() {
                let entry = self
                    .tasks
                    .wait_table()
                    .attach(ep.wq, WakeKind::Task { task }, 0, 0, thread)
                    .map_err(host_to_errno)?;
                attached_guard = Some(TaskWaitGuard::new(&self.tasks, ep.wq, entry));
            }

            let ticket = self.tasks.prepare_wait(task);
            let should_retry = {
                let _guard = ep.lock.read();
                let inner = ep.inner.lock().unwrap();
                !inner.ready_queue.is_empty()
                    || self.tasks.wait_table().sandbox_epoch()
                        != ep.last_sandbox_epoch.load(Ordering::Acquire)
            };
            if should_retry {
                continue;
            }

            match self.tasks.wait_with_ticket(
                owner,
                thread,
                ticket,
                WaitKind::Interruptible,
                deadline,
            ) {
                WaitResult::Woken => continue,
                WaitResult::TimedOut => {
                    timed_out = true;
                    continue;
                }
                WaitResult::InterruptedBySignal => break EpollWaitOutcome::InterruptedBySignal,
                WaitResult::InterruptedByStop => break EpollWaitOutcome::InterruptedByStop,
            }
        };

        if let Some(g) = attached_guard {
            g.detach(thread);
        }
        Ok(outcome)
    }

    fn rescan_all_interests(
        &self,
        vfs: &Vfs,
        ep: &Arc<EpollInstance>,
        observed_epoch: u64,
        thread: &RegisteredThread,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) {
        let items: Vec<(u64, Handle<FileDescription>, u32)> = {
            let _guard = ep.lock.read();
            let inner = ep.inner.lock().unwrap();
            inner
                .by_key
                .iter()
                .filter_map(|(&k, it)| {
                    if it.disabled {
                        None
                    } else {
                        Some((k, it.file, it.events))
                    }
                })
                .collect()
        };

        let mut ready_keys = Vec::new();
        for (key, fh, events) in items {
            if !pin_for_poll(vfs, thread, fh) {
                continue;
            }
            let rev = self.poll_file_readiness(vfs, thread, fh, depth, caller);
            vfs.unpin_file_poll(thread, fh);
            if (rev.bits() & (events | EPOLLERR | EPOLLHUP)) != 0 {
                ready_keys.push(key);
            }
        }

        let _guard = ep.lock.write();
        let mut inner = ep.inner.lock().unwrap();
        for key in ready_keys {
            if let Some(it) = inner.by_key.get_mut(&key)
                && !it.disabled
            {
                it.notify_gen = it.notify_gen.wrapping_add(1);
                if !it.in_ready {
                    it.in_ready = true;
                    inner.ready_queue.push_back(key);
                }
            }
        }
        ep.last_sandbox_epoch
            .fetch_max(observed_epoch, Ordering::AcqRel);
    }

    fn harvest_ready_events(
        &self,
        vfs: &Vfs,
        ep: &Arc<EpollInstance>,
        out: &mut [EpollEvent],
        thread: &RegisteredThread,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> (usize, bool) {
        // Phase 1 (under `EpollReady = 130`): pop a batch of candidate keys. Never more than
        // `out` holds: polling can consume readiness (NVIDIA dataless events), and Linux's
        // `ep_send_events` likewise only polls items it can return.
        let batch_cap = out.len();
        let candidates: Vec<(u64, Handle<FileDescription>, u64)> = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let mut batch = Vec::with_capacity(inner.ready_queue.len().min(batch_cap));
            while batch.len() < batch_cap {
                let Some(key) = inner.ready_queue.pop_front() else {
                    break;
                };
                if let Some(item) = inner.by_key.get_mut(&key) {
                    item.in_ready = false;
                    if !item.disabled {
                        batch.push((key, item.file, item.notify_gen));
                    }
                }
            }
            batch
        };

        if candidates.is_empty() {
            return (0, false);
        }

        // Phase 2 (ZERO locks held): poll current readiness on every candidate!
        let mut polled: Vec<(u64, u64, Option<PollEvents>)> = Vec::with_capacity(candidates.len());
        for (key, fh, snapped_gen) in candidates {
            if !pin_for_poll(vfs, thread, fh) {
                polled.push((key, snapped_gen, None));
                continue;
            }
            let rev = self.poll_file_readiness(vfs, thread, fh, 0, caller);
            vfs.unpin_file_poll(thread, fh);
            polled.push((key, snapped_gen, Some(rev)));
        }

        // Phase 3 (under `EpollReady = 130`): deliver events and apply LT / ET / ONESHOT rules.
        //
        // Undelivered overflow items (and concurrent re-notifications) are re-queued BEFORE
        // delivered level-triggered items so repeated calls with a small `out` buffer
        // round-robin fairly across all ready descriptors without starving any FD.
        // Whenever items remain queued on `ready_queue` after re-insertion, notify `ep.wq`
        // (130 -> 150) and drain deferred wakeups at `held_lock_count() == 0` so concurrent
        // `epoll_wait` sleepers and parent nested epoll instances never hang.
        let mut delivered = 0usize;
        let mut deferred = DeferredList::new();
        let more_ready = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let mut overflow_keys: Vec<u64> = Vec::new();
            let mut delivered_requeue: Vec<u64> = Vec::new();

            for (key, snapped_gen, rev_opt) in polled {
                let Some(item) = inner.by_key.get_mut(&key) else {
                    continue;
                };
                if item.disabled {
                    continue;
                }
                let effective_mask = item.events | EPOLLERR | EPOLLHUP;
                let matched = rev_opt.map_or(0, |r| r.bits() & effective_mask);

                if matched != 0 && delivered < out.len() {
                    out[delivered] = EpollEvent {
                        events: matched,
                        data: item.data,
                    };
                    delivered += 1;

                    if (item.events & EPOLLONESHOT) != 0 {
                        item.disabled = true;
                    } else if ((item.events & EPOLLET) == 0 || item.notify_gen != snapped_gen)
                        && !item.in_ready
                    {
                        item.in_ready = true;
                        delivered_requeue.push(key);
                    }
                } else if matched != 0 && delivered >= out.len() {
                    // Caller's output buffer filled: preserve remaining ready item ahead of
                    // already-delivered LT items!
                    if !item.in_ready {
                        item.in_ready = true;
                        overflow_keys.push(key);
                    }
                } else if item.notify_gen != snapped_gen && !item.in_ready {
                    // Concurrent wakeup arrived during Phase 2: re-check on next pass!
                    item.in_ready = true;
                    overflow_keys.push(key);
                }
            }

            let requeued_any = !overflow_keys.is_empty() || !delivered_requeue.is_empty();
            // Push undelivered overflow keys to the front in reverse order (preserving FIFO
            // ahead of both untouched ready items and newly re-appended LT items).
            for key in overflow_keys.into_iter().rev() {
                inner.ready_queue.push_front(key);
            }
            // Append delivered LT / re-notified ET keys at the back for fair round-robin.
            for key in delivered_requeue {
                inner.ready_queue.push_back(key);
            }

            let has_more = !inner.ready_queue.is_empty();
            if has_more && (delivered > 0 || requeued_any) {
                let _ = self.tasks.wait_table().notify(
                    ep.wq,
                    (PollEvents::IN | PollEvents::RDNORM).bits(),
                    thread,
                    &mut deferred,
                );
            }
            has_more
        };

        if !deferred.is_empty() {
            self.drain_deferred(thread, &mut deferred);
        }

        (delivered, more_ready)
    }

    fn remove_file_watch(&self, file: Handle<FileDescription>, epoll_id: u64, key: u64) {
        let mut watches = self.file_watches.lock().unwrap();
        if let Some(list) = watches.get_mut(&file) {
            list.retain(|&(e, k)| !(e == epoll_id && k == key));
            if list.is_empty() {
                watches.remove(&file);
            }
        }
    }

    pub(crate) fn release_instance(&self, epoll_id: u64, thread: &RegisteredThread) {
        let Some(ep) = self.instances.write().unwrap().remove(&epoll_id) else {
            return;
        };

        let drained: Vec<(u64, EpollInterest)> = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            inner.by_fd_file.clear();
            inner.ready_queue.clear();
            inner.by_key.drain().collect()
        };

        self.graph.lock().unwrap().remove_node(epoll_id);

        for (key, item) in drained {
            self.remove_file_watch(item.file, epoll_id, key);
            for (q, e) in item.wq_entries {
                let _ = self.tasks.wait_table().detach(q, e, thread);
            }
            if let Some(l) = item.listener {
                l.unregister(thread);
            }
        }

        self.tasks.wait_table().destroy_queue(ep.wq, thread);
    }
}

impl EpollWakeDrainer for EpollRegistry {
    fn drain_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList) {
        EpollRegistry::drain_deferred(self, thread, deferred);
    }
}

impl FileReleaseHook for EpollRegistry {
    fn on_file_release(&self, thread: &RegisteredThread, file: Handle<FileDescription>) {
        let watches = self.file_watches.lock().unwrap().remove(&file);
        let Some(watches) = watches else {
            return;
        };
        for (epoll_id, key) in watches {
            let Some(ep) = self.get(epoll_id) else {
                continue;
            };
            let removed = {
                let _guard = ep.lock.write();
                let mut inner = ep.inner.lock().unwrap();
                if let Some(item) = inner.by_key.remove(&key) {
                    inner.by_fd_file.remove(&(item.fd, item.file));
                    inner.ready_queue.retain(|&rk| rk != key);
                    Some(item)
                } else {
                    None
                }
            };
            if let Some(item) = removed {
                if let Some(child_ep) = item.target_epoll_id {
                    self.graph.lock().unwrap().remove_edge(epoll_id, child_ep);
                }
                for (q, e) in item.wq_entries {
                    let _ = self.tasks.wait_table().detach(q, e, thread);
                }
                if let Some(l) = item.listener {
                    l.unregister(thread);
                }
            }
        }
    }
}

impl FileOps for EpollRegistry {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        let Some(ep) = self.get(ctx.backend_id) else {
            return PollEvents::NVAL;
        };
        let cur_epoch = self.tasks.wait_table().sandbox_epoch();
        let _guard = ep.lock.read();
        let inner = ep.inner.lock().unwrap();
        let has_enabled_ready = inner
            .ready_queue
            .iter()
            .any(|k| inner.by_key.get(k).is_some_and(|it| !it.disabled));
        if has_enabled_ready {
            return PollEvents::IN | PollEvents::RDNORM;
        }
        if ep.last_sandbox_epoch.load(Ordering::Acquire) != cur_epoch
            && inner.by_key.values().any(|it| !it.disabled)
        {
            return PollEvents::IN | PollEvents::RDNORM;
        }
        PollEvents::EMPTY
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.release_instance(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.get(ctx.backend_id) {
            Some(ep) => vec![ep.wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn epoll_instance_id(&self, ctx: &FileOpContext<'_>) -> Option<u64> {
        Some(ctx.backend_id)
    }
}

/// Internal snapshot view of a registered `epoll` interest entry.
pub(crate) struct EpollInterestSnapshot {
    pub fd: u32,
    pub file: Handle<FileDescription>,
    pub events: u32,
    pub data: u64,
    pub disabled: bool,
}

impl EpollRegistry {
    /// Snapshot all registered interest entries for `epoll_id` in deterministic order.
    pub(crate) fn snapshot_interests(&self, epoll_id: u64) -> Option<Vec<EpollInterestSnapshot>> {
        let ep = self.get(epoll_id)?;
        let _guard = ep.lock.read();
        let inner = ep.inner.lock().unwrap();
        let mut out: Vec<EpollInterestSnapshot> = inner
            .by_key
            .values()
            .map(|it| EpollInterestSnapshot {
                fd: it.fd,
                file: it.file,
                events: it.events,
                data: it.data,
                disabled: it.disabled,
            })
            .collect();
        out.sort_by_key(|e| (e.fd, e.file.index, e.file.generation));
        Some(out)
    }

    /// Restore a single interest entry onto `epoll_id` watching `target_file` at `fd`.
    /// Must be called with `held_lock_count() == 0`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore_interest(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        epoll_id: u64,
        fd: u32,
        target_file: Handle<FileDescription>,
        ev: EpollEvent,
        disabled: bool,
    ) -> Result<(), Errno> {
        let ep = self.get(epoll_id).ok_or(Errno::EBADF)?;
        let mut supports = false;
        let mut target_ep_id = None;
        vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
            supports = ops.supports_epoll(ctx);
            target_ep_id = ops.epoll_instance_id(ctx);
            Ok(())
        })?;
        if !supports {
            return Err(Errno::EPERM);
        }
        self.ctl_add(vfs, thread, &ep, fd, target_file, target_ep_id, ev, None)?;
        if disabled {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let Some(&key) = inner.by_fd_file.get(&(fd, target_file)) {
                if let Some(it) = inner.by_key.get_mut(&key) {
                    it.disabled = true;
                    it.in_ready = false;
                }
                inner.ready_queue.retain(|&k| k != key);
            }
        }
        Ok(())
    }
}
