//! Linux `signalfd4(2)` / `signalfd(2)` file descriptions backed by per-FD
//! signal masks and [`WaitQueue`] wakeups.
//!
//! # Lock Order & Deferred Wakeups
//! - `SignalFdStore::on_signal_queued` is invoked strictly outside
//!   `LockLevel::ThreadGroupSignal` whenever a signal is queued to a task or
//!   thread group.
//! - Matching `SignalFd` wait queues are notified at `LockLevel::WaitQueue` (150)
//!   with epoll wakeups pushed onto a `DeferredList` and drained strictly with
//!   `held_lock_count() == 0`.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SI_KERNEL, SI_TKILL, SI_USER, SIGBUS, SIGCHLD, SIGFPE, SIGILL, SIGIO, SIGSEGV, SIGSYS, SIGTRAP,
    SigInfo, SigSet,
};
use rvisor_kernel_core::kind::{Task, ThreadGroup, WaitQueue};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{SignalFdNotifier, TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{O_CLOEXEC, O_NONBLOCK, OpenFlags, PollEvents, Stat};
use crate::epoll::EpollRegistry;
use crate::name::host_to_errno;
use crate::ops::{FileOpContext, FileOps};
use crate::pipe::TaskWaitGuard;

/// Non-blocking I/O flag (`SFD_NONBLOCK`).
pub const SFD_NONBLOCK: u32 = O_NONBLOCK;

/// Close-on-exec flag (`SFD_CLOEXEC`).
pub const SFD_CLOEXEC: u32 = O_CLOEXEC;

/// Fixed byte length of Linux `struct signalfd_siginfo` (128 bytes).
pub const SIGNALFD_SIGINFO_SIZE: usize = 128;

/// Linux `SI_TIMER` (`-2`) `si_code` value.
const SI_TIMER: i32 = -2;

/// Encode a kernel [`SigInfo`] into Linux's 128-byte `struct signalfd_siginfo`.
pub fn encode_signalfd_siginfo(info: &SigInfo) -> [u8; SIGNALFD_SIGINFO_SIZE] {
    let mut out = [0u8; SIGNALFD_SIGINFO_SIZE];

    // ssi_signo (0..4), ssi_errno (4..8), ssi_code (8..12)
    out[0..4].copy_from_slice(&(info.signo as u32).to_le_bytes());
    out[4..8].copy_from_slice(&info.errno.to_le_bytes());
    out[8..12].copy_from_slice(&info.code.to_le_bytes());

    let f = &info.fields;
    match info.code {
        SI_USER | SI_TKILL => {
            // ssi_pid (12..16), ssi_uid (16..20)
            out[12..16].copy_from_slice(&f[0..4]);
            out[16..20].copy_from_slice(&f[4..8]);
        }
        SI_TIMER => {
            // ssi_tid (24..28), ssi_overrun (32..36), ssi_int (44..48), ssi_ptr (48..56)
            out[24..28].copy_from_slice(&f[0..4]);
            out[32..36].copy_from_slice(&f[4..8]);
            out[44..48].copy_from_slice(&f[8..12]);
            out[48..56].copy_from_slice(&f[8..16]);
        }
        c if c < 0 => {
            // SI_QUEUE, SI_MESGQ, SI_ASYNCIO, SI_SIGIO, SI_DETHREAD
            out[12..16].copy_from_slice(&f[0..4]);
            out[16..20].copy_from_slice(&f[4..8]);
            out[44..48].copy_from_slice(&f[8..12]);
            out[48..56].copy_from_slice(&f[8..16]);
        }
        c if c > 0 && c != SI_KERNEL => match info.signo {
            SIGCHLD => {
                // ssi_pid (12..16), ssi_uid (16..20), ssi_status (40..44),
                // ssi_utime (56..64), ssi_stime (64..72)
                out[12..16].copy_from_slice(&f[0..4]);
                out[16..20].copy_from_slice(&f[4..8]);
                out[40..44].copy_from_slice(&f[8..12]);
                out[56..64].copy_from_slice(&f[16..24]);
                out[64..72].copy_from_slice(&f[24..32]);
            }
            SIGILL | SIGFPE | SIGSEGV | SIGBUS | SIGTRAP => {
                // ssi_addr (72..80)
                out[72..80].copy_from_slice(&f[0..8]);
            }
            SIGIO => {
                // ssi_band (28..32), ssi_fd (20..24)
                out[28..32].copy_from_slice(&f[0..4]);
                out[20..24].copy_from_slice(&f[8..12]);
            }
            SIGSYS => {
                // ssi_call_addr (88..96), ssi_syscall (84..88), ssi_arch (96..100)
                out[88..96].copy_from_slice(&f[0..8]);
                out[84..88].copy_from_slice(&f[8..12]);
                out[96..100].copy_from_slice(&f[12..16]);
            }
            _ => {}
        },
        _ => {}
    }

    out
}

/// A single kernel `signalfd` instance.
pub struct SignalFd {
    id: u64,
    creator_task: Handle<Task>,
    thread_group: Handle<ThreadGroup>,
    mask: AtomicU64,
    wq: Handle<WaitQueue>,
}

impl SignalFd {
    fn new(
        id: u64,
        creator_task: Handle<Task>,
        thread_group: Handle<ThreadGroup>,
        mask: SigSet,
        wq: Handle<WaitQueue>,
    ) -> Self {
        Self {
            id,
            creator_task,
            thread_group,
            mask: AtomicU64::new(mask.without_uncatchable().0),
            wq,
        }
    }

    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[inline]
    pub fn mask(&self) -> SigSet {
        SigSet(self.mask.load(Ordering::Acquire))
    }

    #[inline]
    pub fn wait_queue(&self) -> Handle<WaitQueue> {
        self.wq
    }

    /// Query non-blocking `POLL*` readiness (`POLLIN | POLLRDNORM` if any pending signal
    /// matches this signalfd's mask) for the calling `(task, thread_group)`, falling back
    /// to the creator handles when no caller context is supplied.
    pub fn poll_readiness_for(
        &self,
        tasks: &TaskTables,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        let mask = self.mask.load(Ordering::Acquire);
        let (task, tg) = caller.unwrap_or((self.creator_task, self.thread_group));
        let pending = tasks.pending_signals_for_handles(task, tg);
        if (pending.0 & mask) != 0 {
            PollEvents::IN | PollEvents::RDNORM
        } else {
            PollEvents::EMPTY
        }
    }

    /// Query non-blocking `POLL*` readiness (`POLLIN | POLLRDNORM` if any pending signal
    /// matches this signalfd's mask).
    pub fn poll_readiness(&self, tasks: &TaskTables) -> PollEvents {
        self.poll_readiness_for(tasks, None)
    }

    fn try_read_batch(
        &self,
        dst: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
        tasks: &TaskTables,
    ) -> Result<usize, Errno> {
        if dst.len() < SIGNALFD_SIGINFO_SIZE {
            return Err(Errno::EINVAL);
        }
        let mask = self.mask();
        let mut written = 0usize;
        while written + SIGNALFD_SIGINFO_SIZE <= dst.len() {
            let Some(info) = tasks.dequeue_signal_in_set(owner, thread, mask) else {
                break;
            };
            let encoded = encode_signalfd_siginfo(&info);
            dst[written..written + SIGNALFD_SIGINFO_SIZE].copy_from_slice(&encoded);
            written += SIGNALFD_SIGINFO_SIZE;
        }
        if written > 0 {
            Ok(written)
        } else {
            Err(Errno::EAGAIN)
        }
    }

    /// Blocking (or `O_NONBLOCK`) `read(2)` on this signalfd.
    pub fn read_blocking(
        &self,
        dst: &mut [u8],
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        tasks: &TaskTables,
    ) -> Result<usize, Errno> {
        if dst.len() < SIGNALFD_SIGINFO_SIZE {
            return Err(Errno::EINVAL);
        }
        match self.try_read_batch(dst, owner, thread, tasks) {
            Err(Errno::EAGAIN) if !nonblock => {}
            other => return other,
        }

        let task = owner.handle();
        let entry = tasks
            .wait_table()
            .attach(self.wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(host_to_errno)?;
        let guard = TaskWaitGuard::new(tasks, self.wq, entry);

        let result = loop {
            let ticket = tasks.prepare_wait(task);
            match self.try_read_batch(dst, owner, thread, tasks) {
                Err(Errno::EAGAIN) => {}
                other => break other,
            }
            match tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None) {
                WaitResult::Woken | WaitResult::TimedOut => continue,
                WaitResult::InterruptedBySignal => break Err(Errno::EINTR),
                WaitResult::InterruptedByStop => break Err(Errno::ERESTARTNOINTR),
            }
        };

        guard.detach(thread);
        result
    }
}

/// Registry of live `signalfd` instances implementing [`FileOps`] for
/// [`crate::FileKind::SIGNALFD`] and [`SignalFdNotifier`] for task signal wakes.
pub struct SignalFdStore {
    next_id: AtomicU64,
    items: RwLock<HashMap<u64, Arc<SignalFd>>>,
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
}

impl SignalFdStore {
    pub fn new(tasks: Arc<TaskTables>, epoll: Arc<EpollRegistry>) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            items: RwLock::new(HashMap::new()),
            tasks,
            epoll,
        })
    }

    /// Validate `signalfd4` flags (`SFD_NONBLOCK | SFD_CLOEXEC`).
    #[inline]
    pub fn validate_flags(flags: u32) -> Result<(), Errno> {
        if (flags & !(SFD_NONBLOCK | SFD_CLOEXEC)) != 0 {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Allocate a fresh `signalfd` object and return its `backend_id`.
    pub fn create(
        &self,
        thread: &RegisteredThread,
        creator_task: Handle<Task>,
        thread_group: Handle<ThreadGroup>,
        mask: SigSet,
    ) -> Result<u64, Errno> {
        let wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(host_to_errno)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let sfd = Arc::new(SignalFd::new(id, creator_task, thread_group, mask, wq));
        self.items.write().unwrap().insert(id, sfd);
        Ok(id)
    }

    #[inline]
    pub fn get(&self, id: u64) -> Option<Arc<SignalFd>> {
        self.items.read().unwrap().get(&id).cloned()
    }

    #[inline]
    pub fn active_count(&self) -> usize {
        self.items.read().unwrap().len()
    }

    /// Query non-blocking readiness for a signalfd backend ID in the given calling
    /// `(task, thread_group)` context (or creator context if `caller` is `None`).
    pub fn poll_readiness_for(
        &self,
        id: u64,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        match self.get(id) {
            Some(sfd) => sfd.poll_readiness_for(&self.tasks, caller),
            None => PollEvents::NVAL,
        }
    }

    /// Replace the signal mask of an existing `signalfd`. Sleeping tasks that share the
    /// updater's signal-handler table are always woken: each checks its own pending signals
    /// against the new mask. Every other waiter is notified only when the updater has a
    /// pending signal in it.
    pub fn update_mask(
        &self,
        id: u64,
        mask: SigSet,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        let sfd = self.get(id).ok_or(Errno::EBADF)?;
        let clean = mask.without_uncatchable();
        sfd.mask.store(clean.0, Ordering::Release);

        let (task, tg) = caller.unwrap_or((sfd.creator_task, sfd.thread_group));
        let pending = self.tasks.pending_signals_for_handles(task, tg);
        if (pending.0 & clean.0) != 0 {
            let mut deferred = DeferredList::new();
            let _ = self.tasks.wait_table().notify(
                sfd.wq,
                (PollEvents::IN | PollEvents::RDNORM).bits(),
                thread,
                &mut deferred,
            );
            if !deferred.is_empty() && held_lock_count() == 0 {
                self.epoll.drain_deferred(thread, &mut deferred);
            }
        } else if let Some(handlers) = self.tasks.task_signal_handlers(thread, task) {
            self.tasks.wait_table().notify_tasks(sfd.wq, thread, &|t| {
                self.tasks.task_signal_handlers(thread, t) == Some(handlers)
            });
        }
        Ok(())
    }

    pub fn read_blocking(
        &self,
        id: u64,
        flags: OpenFlags,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let sfd = self.get(id).ok_or(Errno::EBADF)?;
        sfd.read_blocking(
            buf,
            flags.contains(OpenFlags::NONBLOCK),
            owner,
            thread,
            &self.tasks,
        )
    }

    pub(crate) fn destroy(&self, id: u64, thread: &RegisteredThread) {
        let Some(sfd) = self.items.write().unwrap().remove(&id) else {
            return;
        };
        self.tasks.wait_table().destroy_queue(sfd.wq, thread);
    }
}

impl SignalFdNotifier for SignalFdStore {
    fn on_signal_queued(
        &self,
        _tg: Handle<ThreadGroup>,
        _task: Option<Handle<Task>>,
        signo: i32,
        thread: &RegisteredThread,
    ) {
        let bit = SigSet::of(signo).0;
        if bit == 0 {
            return;
        }
        let matching_wqs: Vec<Handle<WaitQueue>> = {
            let items = self.items.read().unwrap();
            items
                .values()
                .filter(|sfd| (sfd.mask.load(Ordering::Acquire) & bit) != 0)
                .map(|sfd| sfd.wq)
                .collect()
        };
        if matching_wqs.is_empty() {
            return;
        }
        let mut deferred = DeferredList::new();
        let ev = (PollEvents::IN | PollEvents::RDNORM).bits();
        for wq in matching_wqs {
            let _ = self
                .tasks
                .wait_table()
                .notify(wq, ev, thread, &mut deferred);
        }
        if !deferred.is_empty() && held_lock_count() == 0 {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
    }
}

impl FileOps for SignalFdStore {
    fn read(&self, _ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if buf.len() < SIGNALFD_SIGINFO_SIZE {
            return Err(Errno::EINVAL);
        }
        Err(Errno::EAGAIN)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.get(ctx.backend_id) {
            Some(sfd) => sfd.poll_readiness(&self.tasks),
            None => PollEvents::NVAL,
        }
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.destroy(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let sfd = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        Ok(Stat {
            dev: 0,
            ino: sfd.id(),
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
            Some(sfd) => vec![sfd.wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}
