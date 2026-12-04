//! Linux `eventfd2(2)` 64-bit unsigned counter protected at [`LockLevel::PipeOrSocket`] (120).
//!
//! Supports `EFD_NONBLOCK`, `EFD_SEMAPHORE`, and `EFD_CLOEXEC`, full `WaitKind::Interruptible`
//! blocking on zero-read and overflow-write, and deferred `epoll` wakeups via `DeferredList`.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Task, WaitQueue};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{DeferredList, GlobalLock, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{O_CLOEXEC, O_NONBLOCK, OpenFlags, PollEvents, Stat};
use crate::epoll::EpollRegistry;
use crate::ops::{FileOpContext, FileOps};
use crate::pipe::TaskWaitGuard;

/// Semaphore-mode read flag (`EFD_SEMAPHORE`): `read()` decrements counter by `1` and returns `1`.
pub const EFD_SEMAPHORE: u32 = 1;

/// Non-blocking I/O flag (`EFD_NONBLOCK`).
pub const EFD_NONBLOCK: u32 = O_NONBLOCK;

/// Close-on-exec flag (`EFD_CLOEXEC`).
pub const EFD_CLOEXEC: u32 = O_CLOEXEC;

/// Maximum value the `eventfd` counter may hold (`u64::MAX - 1`).
pub const EVENTFD_MAX_COUNTER: u64 = u64::MAX - 1;

struct EventFdInner {
    counter: u64,
    semaphore: bool,
}

/// A single kernel `eventfd` instance.
pub struct EventFd {
    id: u64,
    lock: GlobalLock,
    inner: Mutex<EventFdInner>,
    wq: Handle<WaitQueue>,
}

impl EventFd {
    fn new(id: u64, initval: u32, semaphore: bool, wq: Handle<WaitQueue>) -> Self {
        Self {
            id,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(EventFdInner {
                counter: initval as u64,
                semaphore,
            }),
            wq,
        }
    }

    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[inline]
    pub fn wait_queue(&self) -> Handle<WaitQueue> {
        self.wq
    }

    /// Snapshot the current counter value (for diagnostics / tests).
    pub fn counter(&self) -> u64 {
        let _guard = self.lock.read();
        self.inner.lock().unwrap().counter
    }

    /// Query non-blocking `POLL*` readiness (`POLLIN | POLLRDNORM` if `counter > 0`,
    /// `POLLOUT | POLLWRNORM` if `counter < u64::MAX - 1`).
    pub fn poll_readiness(&self) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        if inner.counter > 0 {
            ev |= PollEvents::IN | PollEvents::RDNORM;
        }
        if inner.counter < EVENTFD_MAX_COUNTER {
            ev |= PollEvents::OUT | PollEvents::WRNORM;
        }
        ev
    }

    /// Non-blocking 8-byte LE read attempt.
    pub fn try_read(
        &self,
        dst: &mut [u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if dst.len() < 8 {
            return Err(Errno::EINVAL);
        }
        let mut deferred = DeferredList::new();
        let val = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if inner.counter == 0 {
                return Err(Errno::EAGAIN);
            }
            let out = if inner.semaphore {
                inner.counter -= 1;
                1u64
            } else {
                let v = inner.counter;
                inner.counter = 0;
                v
            };
            let _ = tasks.wait_table().notify(
                self.wq,
                (PollEvents::OUT | PollEvents::WRNORM).bits(),
                thread,
                &mut deferred,
            );
            out
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        dst[..8].copy_from_slice(&val.to_le_bytes());
        Ok(8)
    }

    /// Blocking (or `O_NONBLOCK`) 8-byte LE read using [`WaitKind::Interruptible`].
    pub fn read_blocking(
        &self,
        dst: &mut [u8],
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if dst.len() < 8 {
            return Err(Errno::EINVAL);
        }
        match self.try_read(dst, thread, tasks, epoll) {
            Err(Errno::EAGAIN) if !nonblock => {}
            other => return other,
        }

        let task = owner.handle();
        let entry = tasks
            .wait_table()
            .attach(self.wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(HostError::to_errno)?;
        let guard = TaskWaitGuard::new(tasks, self.wq, entry);

        let result = loop {
            let ticket = tasks.prepare_wait(task);
            match self.try_read(dst, thread, tasks, epoll) {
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

    /// Non-blocking 8-byte LE write attempt (rejects `u64::MAX` with `EINVAL`).
    pub fn try_write(
        &self,
        src: &[u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if src.len() < 8 {
            return Err(Errno::EINVAL);
        }
        let val = u64::from_le_bytes(src[..8].try_into().unwrap());
        if val == u64::MAX {
            return Err(Errno::EINVAL);
        }
        let mut deferred = DeferredList::new();
        {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if EVENTFD_MAX_COUNTER - inner.counter < val {
                return Err(Errno::EAGAIN);
            }
            inner.counter += val;
            if inner.counter > 0 {
                let _ = tasks.wait_table().notify(
                    self.wq,
                    (PollEvents::IN | PollEvents::RDNORM).bits(),
                    thread,
                    &mut deferred,
                );
            }
        }
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        Ok(8)
    }

    /// Blocking (or `O_NONBLOCK`) 8-byte LE write using [`WaitKind::Interruptible`].
    pub fn write_blocking(
        &self,
        src: &[u8],
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if src.len() < 8 {
            return Err(Errno::EINVAL);
        }
        let val = u64::from_le_bytes(src[..8].try_into().unwrap());
        if val == u64::MAX {
            return Err(Errno::EINVAL);
        }
        match self.try_write(src, thread, tasks, epoll) {
            Err(Errno::EAGAIN) if !nonblock => {}
            other => return other,
        }

        let task = owner.handle();
        let entry = tasks
            .wait_table()
            .attach(self.wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(HostError::to_errno)?;
        let guard = TaskWaitGuard::new(tasks, self.wq, entry);

        let result = loop {
            let ticket = tasks.prepare_wait(task);
            match self.try_write(src, thread, tasks, epoll) {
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

/// Registry of live `eventfd` instances implementing [`FileOps`] for [`crate::FileKind::EVENTFD`].
pub struct EventFdStore {
    next_id: AtomicU64,
    items: RwLock<HashMap<u64, Arc<EventFd>>>,
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
}

impl EventFdStore {
    pub fn new(tasks: Arc<TaskTables>, epoll: Arc<EpollRegistry>) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            items: RwLock::new(HashMap::new()),
            tasks,
            epoll,
        })
    }

    /// Validate `eventfd2` flags (`EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC`).
    #[inline]
    pub fn validate_flags(flags: u32) -> Result<(), Errno> {
        if (flags & !(EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC)) != 0 {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Allocate a fresh `eventfd` object and return its `backend_id`.
    pub fn create(
        &self,
        thread: &RegisteredThread,
        initval: u32,
        semaphore: bool,
    ) -> Result<u64, Errno> {
        let wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(HostError::to_errno)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let efd = Arc::new(EventFd::new(id, initval, semaphore, wq));
        self.items.write().unwrap().insert(id, efd);
        Ok(id)
    }

    #[inline]
    pub fn get(&self, id: u64) -> Option<Arc<EventFd>> {
        self.items.read().unwrap().get(&id).cloned()
    }

    #[inline]
    pub fn active_count(&self) -> usize {
        self.items.read().unwrap().len()
    }

    pub fn read_blocking(
        &self,
        id: u64,
        flags: OpenFlags,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let efd = self.get(id).ok_or(Errno::EBADF)?;
        efd.read_blocking(
            buf,
            flags.contains(OpenFlags::NONBLOCK),
            owner,
            thread,
            &self.tasks,
            &self.epoll,
        )
    }

    pub fn write_blocking(
        &self,
        id: u64,
        flags: OpenFlags,
        data: &[u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let efd = self.get(id).ok_or(Errno::EBADF)?;
        efd.write_blocking(
            data,
            flags.contains(OpenFlags::NONBLOCK),
            owner,
            thread,
            &self.tasks,
            &self.epoll,
        )
    }

    pub(crate) fn destroy(&self, id: u64, thread: &RegisteredThread) {
        let Some(efd) = self.items.write().unwrap().remove(&id) else {
            return;
        };
        self.tasks.wait_table().destroy_queue(efd.wq, thread);
    }

    /// Snapshot `(counter, semaphore)` of a live `eventfd` for VFS snapshotting.
    pub(crate) fn snapshot_eventfd(&self, id: u64) -> Option<(u64, bool)> {
        let efd = self.get(id)?;
        let _guard = efd.lock.read();
        let inner = efd.inner.lock().unwrap();
        Some((inner.counter, inner.semaphore))
    }

    /// Restore an `eventfd` with an exact 64-bit `counter` and `semaphore` mode.
    pub(crate) fn restore(
        &self,
        thread: &RegisteredThread,
        counter: u64,
        semaphore: bool,
    ) -> Result<u64, Errno> {
        if counter > EVENTFD_MAX_COUNTER {
            return Err(Errno::EINVAL);
        }
        let wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(HostError::to_errno)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let efd = Arc::new(EventFd {
            id,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(EventFdInner { counter, semaphore }),
            wq,
        });
        self.items.write().unwrap().insert(id, efd);
        Ok(id)
    }
}

impl FileOps for EventFdStore {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let efd = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        efd.try_read(buf, ctx.thread, &self.tasks, &self.epoll)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        let efd = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        efd.try_write(data, ctx.thread, &self.tasks, &self.epoll)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.get(ctx.backend_id) {
            Some(efd) => efd.poll_readiness(),
            None => PollEvents::NVAL,
        }
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.destroy(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let efd = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        Ok(Stat {
            dev: 0,
            ino: efd.id(),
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
            Some(efd) => vec![efd.wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}
