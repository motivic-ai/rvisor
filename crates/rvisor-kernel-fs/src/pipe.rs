//! POSIX anonymous pipes (`pipe2`, `F_GETPIPE_SZ`, `F_SETPIPE_SZ`) backed by a
//! circular byte buffer locked at [`LockLevel::PipeOrSocket`] (120).
//!
//! # Lock Order & Deferred Wakeups
//! - Pipe buffer mutations hold `LockLevel::PipeOrSocket` (120) and notify
//!   `WaitTable` queues at `LockLevel::WaitQueue` (150) (`120 < 150`).
//! - Epoll notifications are NEVER invoked under `PipeOrSocket` or `WaitQueue`;
//!   they are appended onto a `DeferredList` and drained strictly after dropping
//!   `PipeOrSocket` (`held_lock_count() == 0`).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitEntry, WaitQueue};
use rvisor_kernel_table::{DeferredList, GlobalLock, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{O_CLOEXEC, O_NONBLOCK, OpenFlags, PollEvents, S_IFIFO, Stat};
use crate::epoll::EpollRegistry;
use crate::name::host_to_errno;
use crate::ops::{FileOpContext, FileOps};
use crate::pty::FIONREAD;

/// Guaranteed atomic write threshold for POSIX pipes (`PIPE_BUF`).
pub const PIPE_BUF: usize = 4096;

/// Default circular buffer capacity (64 KiB, matching Linux default 16 × 4 KiB pages).
pub const DEFAULT_PIPE_CAPACITY: usize = 64 * 1024;

/// Minimum pipe capacity (`4 KiB`, one page; ensures `capacity >= PIPE_BUF`).
pub const MIN_PIPE_CAPACITY: usize = 4096;

/// Maximum pipe capacity (`1 MiB`, matching Linux default `fs.pipe-max-size`).
pub const MAX_PIPE_CAPACITY: usize = 1024 * 1024;

/// `fcntl(2)` command: set pipe capacity (`F_SETPIPE_SZ`).
pub const F_SETPIPE_SZ: i32 = 1031;

/// `fcntl(2)` command: get pipe capacity (`F_GETPIPE_SZ`).
pub const F_GETPIPE_SZ: i32 = 1032;

/// `FileDescMeta::backend_aux` tag identifying the read end of a pipe.
pub const PIPE_END_READ: u64 = 0;

/// `FileDescMeta::backend_aux` tag identifying the write end of a pipe.
pub const PIPE_END_WRITE: u64 = 1;

/// Panic-safe wait-queue detach guard ensuring zero leaked [`WaitEntry`] rows on
/// normal return or unwind without holding an immutable `&RegisteredThread` borrow
/// across `&mut RegisteredThread` wait calls.
pub(crate) struct TaskWaitGuard<'a> {
    tasks: &'a TaskTables,
    queue: Handle<WaitQueue>,
    entry: Handle<WaitEntry>,
    active: bool,
}

impl<'a> TaskWaitGuard<'a> {
    pub(crate) fn new(
        tasks: &'a TaskTables,
        queue: Handle<WaitQueue>,
        entry: Handle<WaitEntry>,
    ) -> Self {
        Self {
            tasks,
            queue,
            entry,
            active: true,
        }
    }

    pub(crate) fn detach(mut self, thread: &RegisteredThread) {
        if self.active {
            self.active = false;
            let _ = self
                .tasks
                .wait_table()
                .detach(self.queue, self.entry, thread);
        }
    }
}

impl Drop for TaskWaitGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let tmp = self.tasks.quiescence().register();
            let _ = self.tasks.wait_table().detach(self.queue, self.entry, &tmp);
        }
    }
}

/// Fixed-capacity circular byte buffer supporting O(1) read/write and resizing.
struct PipeRing {
    buf: Vec<u8>,
    head: usize,
    len: usize,
}

impl PipeRing {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0u8; capacity],
            head: 0,
            len: 0,
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.len == self.buf.len()
    }

    #[inline]
    fn free_space(&self) -> usize {
        self.buf.len() - self.len
    }

    fn read_into(&mut self, dst: &mut [u8]) -> usize {
        let n = self.len.min(dst.len());
        if n == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let first = (cap - self.head).min(n);
        dst[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let second = n - first;
        if second > 0 {
            dst[first..n].copy_from_slice(&self.buf[..second]);
        }
        self.head = (self.head + n) % cap;
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        }
        n
    }

    fn write_from(&mut self, src: &[u8]) -> usize {
        let n = self.free_space().min(src.len());
        if n == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let tail = (self.head + self.len) % cap;
        let first = (cap - tail).min(n);
        self.buf[tail..tail + first].copy_from_slice(&src[..first]);
        let second = n - first;
        if second > 0 {
            self.buf[..second].copy_from_slice(&src[first..n]);
        }
        self.len += n;
        n
    }

    fn resize(&mut self, new_cap: usize) -> Result<(), Errno> {
        if new_cap < self.len {
            return Err(Errno::EBUSY);
        }
        if new_cap == self.buf.len() {
            return Ok(());
        }
        let mut next = vec![0u8; new_cap];
        if self.len > 0 {
            let cap = self.buf.len();
            let first = (cap - self.head).min(self.len);
            next[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
            let second = self.len - first;
            if second > 0 {
                next[first..self.len].copy_from_slice(&self.buf[..second]);
            }
        }
        self.buf = next;
        self.head = 0;
        Ok(())
    }
}

struct PipeInner {
    ring: PipeRing,
    readers: u32,
    writers: u32,
}

/// A single kernel pipe object shared by its read and write file descriptions.
pub struct Pipe {
    id: u64,
    lock: GlobalLock,
    inner: Mutex<PipeInner>,
    read_wq: Handle<WaitQueue>,
    write_wq: Handle<WaitQueue>,
}

impl Pipe {
    fn new(
        id: u64,
        capacity: usize,
        read_wq: Handle<WaitQueue>,
        write_wq: Handle<WaitQueue>,
    ) -> Self {
        Self {
            id,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(PipeInner {
                ring: PipeRing::new(capacity),
                readers: 1,
                writers: 1,
            }),
            read_wq,
            write_wq,
        }
    }

    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[inline]
    pub fn read_wait_queue(&self) -> Handle<WaitQueue> {
        self.read_wq
    }

    #[inline]
    pub fn write_wait_queue(&self) -> Handle<WaitQueue> {
        self.write_wq
    }

    /// Current pipe capacity in bytes (`F_GETPIPE_SZ`).
    pub fn capacity(&self) -> usize {
        let _guard = self.lock.read();
        self.inner.lock().unwrap().ring.capacity()
    }

    /// Current buffered readable byte count (`FIONREAD`).
    pub fn readable_bytes(&self) -> usize {
        let _guard = self.lock.read();
        self.inner.lock().unwrap().ring.len()
    }

    /// Resize the pipe buffer (`F_SETPIPE_SZ`), rounding up to a power-of-two page
    /// multiple in `MIN_PIPE_CAPACITY..=MAX_PIPE_CAPACITY`.
    pub fn set_capacity(
        &self,
        requested: usize,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if requested > MAX_PIPE_CAPACITY {
            return Err(Errno::EINVAL);
        }
        let target = requested
            .max(MIN_PIPE_CAPACITY)
            .checked_next_power_of_two()
            .ok_or(Errno::EINVAL)?
            .min(MAX_PIPE_CAPACITY);

        let mut deferred = DeferredList::new();
        {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let old_cap = inner.ring.capacity();
            inner.ring.resize(target)?;
            if target > old_cap && inner.readers > 0 {
                let _ = tasks.wait_table().notify(
                    self.write_wq,
                    PollEvents::OUT.bits(),
                    thread,
                    &mut deferred,
                );
            }
        }
        epoll.drain_deferred(thread, &mut deferred);
        Ok(target)
    }

    /// Query non-blocking `POLL*` readiness for `end` (`PIPE_END_READ` or `PIPE_END_WRITE`).
    pub fn poll_readiness(&self, end: u64) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        if end == PIPE_END_READ {
            if !inner.ring.is_empty() {
                ev |= PollEvents::IN;
            }
            if inner.writers == 0 {
                ev |= PollEvents::HUP;
            }
        } else if inner.readers == 0 {
            ev |= PollEvents::ERR;
        } else if !inner.ring.is_full() {
            ev |= PollEvents::OUT;
        }
        ev
    }

    /// Non-blocking read attempt. Returns `Ok(0)` on EOF (`writers == 0` and empty),
    /// `Err(Errno::EAGAIN)` when empty with live writers.
    pub fn try_read(
        &self,
        dst: &mut [u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if !inner.ring.is_empty() {
                let n = inner.ring.read_into(dst);
                if inner.readers > 0 {
                    let _ = tasks.wait_table().notify(
                        self.write_wq,
                        PollEvents::OUT.bits(),
                        thread,
                        &mut deferred,
                    );
                }
                Ok(n)
            } else if inner.writers == 0 {
                Ok(0)
            } else {
                Err(Errno::EAGAIN)
            }
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        res
    }

    /// Blocking (or `O_NONBLOCK`) POSIX pipe read using [`WaitKind::Interruptible`].
    ///
    /// Returns:
    /// - `Ok(n)` (`n > 0`) on read data,
    /// - `Ok(0)` on EOF (empty + `writers == 0`),
    /// - `Err(Errno::EAGAIN)` when `nonblock` and empty with live writers,
    /// - `Err(Errno::EINTR)` on `WaitResult::InterruptedBySignal`,
    /// - `Err(Errno::ERESTARTNOINTR)` on `WaitResult::InterruptedByStop` (restartable).
    pub fn read_blocking(
        &self,
        dst: &mut [u8],
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        match self.try_read(dst, thread, tasks, epoll) {
            Err(Errno::EAGAIN) if !nonblock => {}
            other => return other,
        }

        let task = owner.handle();
        let entry = tasks
            .wait_table()
            .attach(self.read_wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(host_to_errno)?;
        let guard = TaskWaitGuard::new(tasks, self.read_wq, entry);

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

    fn try_write_inner(
        &self,
        src: &[u8],
        atomic: bool,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if inner.readers == 0 {
                Err(Errno::EPIPE)
            } else {
                let free = inner.ring.free_space();
                if free == 0 || (atomic && free < src.len()) {
                    Err(Errno::EAGAIN)
                } else {
                    let n = inner.ring.write_from(src);
                    let _ = tasks.wait_table().notify(
                        self.read_wq,
                        PollEvents::IN.bits(),
                        thread,
                        &mut deferred,
                    );
                    Ok(n)
                }
            }
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        res
    }

    /// Non-blocking POSIX pipe write attempt.
    ///
    /// - Returns `Err(Errno::EPIPE)` (signaling caller to raise `SIGPIPE`) when `readers == 0`.
    /// - Enforces all-or-nothing atomicity for `src.len() <= PIPE_BUF`.
    pub fn try_write(
        &self,
        src: &[u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        self.try_write_inner(src, src.len() <= PIPE_BUF, thread, tasks, epoll)
    }

    /// Blocking (or `O_NONBLOCK`) POSIX pipe write using [`WaitKind::Interruptible`].
    ///
    /// - Enforces atomic writes for `src.len() <= PIPE_BUF`.
    /// - Returns `Err(Errno::EPIPE)` when `readers == 0` and no bytes have been written yet
    ///   (signaling caller to raise `SIGPIPE`).
    /// - Returns `Err(Errno::EINTR)` on signal interruption or `Err(Errno::ERESTARTNOINTR)`
    ///   on stop-the-world interruption when zero bytes were written; returns `Ok(written)`
    ///   if partial progress was already made on a `len > PIPE_BUF` write.
    pub fn write_blocking(
        &self,
        src: &[u8],
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }
        let atomic = src.len() <= PIPE_BUF;
        if nonblock {
            return self.try_write_inner(src, atomic, thread, tasks, epoll);
        }

        let mut total_written = 0usize;
        match self.try_write_inner(src, atomic, thread, tasks, epoll) {
            Ok(n) => {
                total_written += n;
                if total_written == src.len() {
                    return Ok(total_written);
                }
            }
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }

        let task = owner.handle();
        let entry = tasks
            .wait_table()
            .attach(self.write_wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(host_to_errno)?;
        let guard = TaskWaitGuard::new(tasks, self.write_wq, entry);

        let result = loop {
            let ticket = tasks.prepare_wait(task);
            match self.try_write_inner(&src[total_written..], atomic, thread, tasks, epoll) {
                Ok(n) => {
                    total_written += n;
                    if total_written == src.len() {
                        break Ok(total_written);
                    }
                    continue;
                }
                Err(Errno::EAGAIN) => {}
                Err(e) => {
                    break if total_written > 0 {
                        Ok(total_written)
                    } else {
                        Err(e)
                    };
                }
            }
            match tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None) {
                WaitResult::Woken | WaitResult::TimedOut => continue,
                WaitResult::InterruptedBySignal => {
                    break if total_written > 0 {
                        Ok(total_written)
                    } else {
                        Err(Errno::EINTR)
                    };
                }
                WaitResult::InterruptedByStop => {
                    break if total_written > 0 {
                        Ok(total_written)
                    } else {
                        Err(Errno::ERESTARTNOINTR)
                    };
                }
            }
        };

        guard.detach(thread);
        result
    }

    /// Close one end (`PIPE_END_READ` or `PIPE_END_WRITE`), returning `true` if both
    /// ends have now reached zero references and the pipe should be destroyed.
    fn close_end(
        &self,
        end: u64,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> bool {
        let mut deferred = DeferredList::new();
        let destroy = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if end == PIPE_END_READ {
                inner.readers = inner.readers.saturating_sub(1);
                if inner.readers == 0 {
                    let _ = tasks.wait_table().notify(
                        self.write_wq,
                        PollEvents::ERR.bits(),
                        thread,
                        &mut deferred,
                    );
                }
            } else {
                inner.writers = inner.writers.saturating_sub(1);
                if inner.writers == 0 {
                    let _ = tasks.wait_table().notify(
                        self.read_wq,
                        (PollEvents::HUP | PollEvents::IN).bits(),
                        thread,
                        &mut deferred,
                    );
                }
            }
            inner.readers == 0 && inner.writers == 0
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        destroy
    }
}

/// Registry of live kernel pipes, implementing [`FileOps`] for [`crate::FileKind::PIPE`].
pub struct PipeStore {
    next_id: AtomicU64,
    pipes: RwLock<HashMap<u64, Arc<Pipe>>>,
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
}

impl PipeStore {
    pub fn new(tasks: Arc<TaskTables>, epoll: Arc<EpollRegistry>) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            pipes: RwLock::new(HashMap::new()),
            tasks,
            epoll,
        })
    }

    /// Allocate a fresh pipe with [`DEFAULT_PIPE_CAPACITY`] and return its `pipe_id`.
    pub fn create_pipe(&self, thread: &RegisteredThread) -> Result<u64, Errno> {
        self.create_pipe_with_capacity(thread, DEFAULT_PIPE_CAPACITY)
    }

    /// Allocate a fresh pipe with an explicit initial capacity.
    pub fn create_pipe_with_capacity(
        &self,
        thread: &RegisteredThread,
        capacity: usize,
    ) -> Result<u64, Errno> {
        let cap = capacity.clamp(MIN_PIPE_CAPACITY, MAX_PIPE_CAPACITY);
        let read_wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(host_to_errno)?;
        let write_wq = match self.tasks.wait_table().create_queue(thread) {
            Ok(q) => q,
            Err(e) => {
                self.tasks.wait_table().destroy_queue(read_wq, thread);
                return Err(host_to_errno(e));
            }
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let pipe = Arc::new(Pipe::new(id, cap, read_wq, write_wq));
        self.pipes.write().unwrap().insert(id, pipe);
        Ok(id)
    }

    /// Validate `pipe2(2)` flags (`O_NONBLOCK | O_CLOEXEC` only).
    #[inline]
    pub fn validate_pipe_flags(flags: u32) -> Result<OpenFlags, Errno> {
        if (flags & !(O_NONBLOCK | O_CLOEXEC)) != 0 {
            return Err(Errno::EINVAL);
        }
        Ok(OpenFlags::from_bits(flags))
    }

    /// Look up a live pipe by ID.
    #[inline]
    pub fn get(&self, id: u64) -> Option<Arc<Pipe>> {
        self.pipes.read().unwrap().get(&id).cloned()
    }

    /// Number of currently live pipes (for diagnostics / leak tests).
    #[inline]
    pub fn active_count(&self) -> usize {
        self.pipes.read().unwrap().len()
    }

    /// Blocking read on a pipe `FileDescription`.
    pub fn read_blocking(
        &self,
        pipe_id: u64,
        end: u64,
        flags: OpenFlags,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        if end != PIPE_END_READ || !flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.read_blocking(
            buf,
            flags.contains(OpenFlags::NONBLOCK),
            owner,
            thread,
            &self.tasks,
            &self.epoll,
        )
    }

    /// Blocking write on a pipe `FileDescription`.
    pub fn write_blocking(
        &self,
        pipe_id: u64,
        end: u64,
        flags: OpenFlags,
        data: &[u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        if end != PIPE_END_WRITE || !flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.write_blocking(
            data,
            flags.contains(OpenFlags::NONBLOCK),
            owner,
            thread,
            &self.tasks,
            &self.epoll,
        )
    }

    /// Query `F_GETPIPE_SZ` for `pipe_id`.
    pub fn get_size(&self, pipe_id: u64) -> Result<usize, Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        Ok(pipe.capacity())
    }

    /// Apply `F_SETPIPE_SZ` for `pipe_id`.
    pub fn set_size(
        &self,
        pipe_id: u64,
        requested: usize,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.set_capacity(requested, thread, &self.tasks, &self.epoll)
    }

    pub(crate) fn destroy_pipe(&self, pipe_id: u64, thread: &RegisteredThread) {
        let Some(pipe) = self.pipes.write().unwrap().remove(&pipe_id) else {
            return;
        };
        self.tasks.wait_table().destroy_queue(pipe.read_wq, thread);
        self.tasks.wait_table().destroy_queue(pipe.write_wq, thread);
    }
}

impl FileOps for PipeStore {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if ctx.backend_aux != PIPE_END_READ || !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pipe.try_read(buf, ctx.thread, &self.tasks, &self.epoll)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if ctx.backend_aux != PIPE_END_WRITE || !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pipe.try_write(data, ctx.thread, &self.tasks, &self.epoll)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.get(ctx.backend_id) {
            Some(pipe) => pipe.poll_readiness(ctx.backend_aux),
            None => PollEvents::NVAL,
        }
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, _arg: u64) -> Result<u64, Errno> {
        if cmd == FIONREAD {
            let pipe = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
            return Ok(pipe.readable_bytes() as u64);
        }
        Err(Errno::ENOTTY)
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        let should_destroy = match self.get(ctx.backend_id) {
            Some(pipe) => pipe.close_end(ctx.backend_aux, ctx.thread, &self.tasks, &self.epoll),
            None => false,
        };
        if should_destroy {
            self.destroy_pipe(ctx.backend_id, ctx.thread);
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let pipe = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        Ok(Stat {
            dev: 0,
            ino: pipe.id(),
            mode: S_IFIFO | 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            size: pipe.readable_bytes() as u64,
            blksize: PIPE_BUF as u32,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.get(ctx.backend_id) {
            Some(pipe) => {
                if ctx.backend_aux == PIPE_END_READ {
                    vec![pipe.read_wq]
                } else {
                    vec![pipe.write_wq]
                }
            }
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}
