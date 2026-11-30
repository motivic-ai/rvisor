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
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGPIPE, SigInfo};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitEntry, WaitQueue};
use rvisor_kernel_table::{DeferredList, GlobalLock, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{O_CLOEXEC, O_DIRECT, O_NONBLOCK, OpenFlags, PollEvents, S_IFIFO, Stat};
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

/// `FileDescMeta::backend_aux` tag for a FIFO opened `O_RDWR`: both ends at once.
pub const PIPE_END_BOTH: u64 = 2;

/// The end tag's bits of `backend_aux`. A FIFO read end opened `O_NONBLOCK` before any
/// writer keeps `(w_counter + 1) << 2` above them: no `POLLHUP` until a writer has come
/// (Linux `f_version`).
const PIPE_END_MASK: u64 = 3;

#[inline]
fn reads(aux: u64) -> bool {
    aux & PIPE_END_MASK != PIPE_END_WRITE
}

#[inline]
fn writes(aux: u64) -> bool {
    aux & PIPE_END_MASK != PIPE_END_READ
}

/// A FIFO's identity: `(filesystem id, inode number)`.
pub type FifoKey = (u64, u64);

/// Result of [`PipeStore::fifo_open`]: the FIFO's pipe, the description's `backend_aux`,
/// and, for a blocking open that found no partner, the partner's open counter to wait on.
#[derive(Copy, Clone, Debug)]
pub struct FifoOpen {
    pub pipe_id: u64,
    pub backend_aux: u64,
    pub wait_for_partner: Option<u64>,
}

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

/// Fixed-capacity circular byte buffer supporting O(1) read/write, resizing,
/// and optional `O_DIRECT` packet boundaries.
struct PipeRing {
    buf: Vec<u8>,
    head: usize,
    len: usize,
    /// Chunk boundaries queued when `O_DIRECT` packets are present: `(len, is_packet)`.
    /// Empty in pure streaming mode for zero overhead.
    packets: VecDeque<(usize, bool)>,
}

impl PipeRing {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0u8; capacity],
            head: 0,
            len: 0,
            packets: VecDeque::new(),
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

    fn peek_into(&self, dst: &mut [u8]) -> usize {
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
        n
    }

    fn discard(&mut self, count: usize) {
        let n = self.len.min(count);
        if n == 0 {
            return;
        }
        let cap = self.buf.len();
        self.head = (self.head + n) % cap;
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        }
    }

    fn read_into(&mut self, dst: &mut [u8]) -> usize {
        if let Some(&(chunk_len, is_packet)) = self.packets.front() {
            let avail = chunk_len.min(self.len);
            if is_packet {
                self.packets.pop_front();
                let copied = avail.min(dst.len());
                if copied > 0 {
                    self.peek_into(&mut dst[..copied]);
                }
                self.discard(avail);
                return copied;
            }
            let copied = avail.min(dst.len());
            if copied > 0 {
                self.peek_into(&mut dst[..copied]);
                self.discard(copied);
            }
            if copied >= chunk_len || self.len == 0 {
                self.packets.pop_front();
            } else if let Some((front_len, _)) = self.packets.front_mut() {
                *front_len -= copied;
            }
            return copied;
        }
        let n = self.peek_into(dst);
        self.discard(n);
        n
    }

    fn write_raw(&mut self, src: &[u8]) -> usize {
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

    fn write_from(&mut self, src: &[u8]) -> usize {
        let n = self.write_raw(src);
        if n > 0 && !self.packets.is_empty() {
            if let Some((last_len, false)) = self.packets.back_mut() {
                *last_len += n;
            } else {
                self.packets.push_back((n, false));
            }
        }
        n
    }

    fn write_from_direct(&mut self, src: &[u8]) -> usize {
        let mut total = 0usize;
        while total < src.len() && self.free_space() > 0 {
            let chunk_len = (src.len() - total).min(PIPE_BUF).min(self.free_space());
            if self.packets.is_empty() && self.len > 0 {
                self.packets.push_back((self.len, false));
            }
            let written = self.write_raw(&src[total..total + chunk_len]);
            if written == 0 {
                break;
            }
            self.packets.push_back((written, true));
            total += written;
        }
        total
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
    /// Opens of each end so far (Linux `r_counter`/`w_counter`); a blocked FIFO open
    /// waits for its partner's counter to move.
    r_counter: u64,
    w_counter: u64,
}

impl PipeInner {
    fn partner_counter(&self, end: u64) -> u64 {
        if end == PIPE_END_READ {
            self.w_counter
        } else {
            self.r_counter
        }
    }
}

/// A single kernel pipe object shared by its read and write file descriptions.
pub struct Pipe {
    id: u64,
    fifo: Option<FifoKey>,
    lock: GlobalLock,
    inner: Mutex<PipeInner>,
    read_wq: Handle<WaitQueue>,
    write_wq: Handle<WaitQueue>,
}

impl Pipe {
    fn new(
        id: u64,
        fifo: Option<FifoKey>,
        capacity: usize,
        read_wq: Handle<WaitQueue>,
        write_wq: Handle<WaitQueue>,
    ) -> Self {
        let ends = u32::from(fifo.is_none());
        Self {
            id,
            fifo,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(PipeInner {
                ring: PipeRing::new(capacity),
                readers: ends,
                writers: ends,
                r_counter: 0,
                w_counter: 0,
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

    /// Current writable free space in bytes, or `Err(Errno::EPIPE)` when all readers have closed.
    pub fn writable_bytes(&self) -> Result<usize, Errno> {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        if inner.readers == 0 {
            Err(Errno::EPIPE)
        } else {
            Ok(inner.ring.free_space())
        }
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
                    (PollEvents::OUT | PollEvents::WRNORM).bits(),
                    thread,
                    &mut deferred,
                );
            }
        }
        epoll.drain_deferred(thread, &mut deferred);
        Ok(target)
    }

    /// Query non-blocking `POLL*` readiness for the description whose `backend_aux` is `end`.
    pub fn poll_readiness(&self, end: u64) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        if reads(end) {
            if !inner.ring.is_empty() {
                ev |= PollEvents::IN | PollEvents::RDNORM;
            }
            if inner.writers == 0 && end >> 2 != inner.w_counter + 1 {
                ev |= PollEvents::HUP;
            }
        }
        if writes(end) {
            if inner.readers == 0 {
                ev |= PollEvents::ERR | PollEvents::OUT | PollEvents::WRNORM;
            } else if !inner.ring.is_full() {
                ev |= PollEvents::OUT | PollEvents::WRNORM;
            }
        }
        ev
    }

    /// Non-blocking peek of buffered bytes without consuming them (`tee(2)`).
    /// Returns `Ok(0)` on EOF (`writers == 0` and empty), `Err(Errno::EAGAIN)` when empty
    /// with live writers.
    pub fn try_peek(&self, dst: &mut [u8]) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        if !inner.ring.is_empty() {
            Ok(inner.ring.peek_into(dst))
        } else if inner.writers == 0 {
            Ok(0)
        } else {
            Err(Errno::EAGAIN)
        }
    }

    /// Wait until the pipe has at least `min_space` writable bytes (clamped to `1..=capacity`),
    /// or all readers have closed (`Err(Errno::EPIPE)`).
    pub fn wait_writable(
        &self,
        min_space: usize,
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        tasks: &TaskTables,
    ) -> Result<usize, Errno> {
        let check = || -> Result<usize, Errno> {
            let _guard = self.lock.read();
            let inner = self.inner.lock().unwrap();
            if inner.readers == 0 {
                Err(Errno::EPIPE)
            } else {
                let need = min_space.min(inner.ring.capacity()).max(1);
                let free = inner.ring.free_space();
                if free >= need {
                    Ok(free)
                } else {
                    Err(Errno::EAGAIN)
                }
            }
        };
        match check() {
            Err(Errno::EAGAIN) if !nonblock => {}
            other => return other,
        }
        let task = owner.handle();
        let entry = tasks
            .wait_table()
            .attach(self.write_wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(host_to_errno)?;
        let guard = TaskWaitGuard::new(tasks, self.write_wq, entry);
        let result = loop {
            let ticket = tasks.prepare_wait(task);
            match check() {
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
                        (PollEvents::OUT | PollEvents::WRNORM).bits(),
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
        direct: bool,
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
                    let n = if direct {
                        inner.ring.write_from_direct(src)
                    } else {
                        inner.ring.write_from(src)
                    };
                    let _ = tasks.wait_table().notify(
                        self.read_wq,
                        (PollEvents::IN | PollEvents::RDNORM).bits(),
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
        self.try_write_inner(src, src.len() <= PIPE_BUF, false, thread, tasks, epoll)
    }

    /// Non-blocking POSIX pipe write attempt with explicit `O_DIRECT` packet-mode toggle.
    pub fn try_write_direct(
        &self,
        src: &[u8],
        direct: bool,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        self.try_write_inner(src, src.len() <= PIPE_BUF, direct, thread, tasks, epoll)
    }

    /// Blocking (or `O_NONBLOCK`) POSIX pipe write using [`WaitKind::Interruptible`].
    ///
    /// - Enforces atomic writes for `src.len() <= PIPE_BUF`.
    /// - Returns `Err(Errno::EPIPE)` when `readers == 0` and no bytes have been written yet
    ///   (signaling caller to raise `SIGPIPE`). When the readers go away after a partial
    ///   write it returns the partial count and queues `SIGPIPE` itself, as Linux does.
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
        self.write_blocking_with_mode(src, nonblock, false, owner, thread, tasks, epoll)
    }

    /// Blocking (or `O_NONBLOCK`) POSIX pipe write with optional `O_DIRECT` packet mode.
    #[allow(clippy::too_many_arguments)]
    pub fn write_blocking_with_mode(
        &self,
        src: &[u8],
        nonblock: bool,
        direct: bool,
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
            return self.try_write_inner(src, atomic, direct, thread, tasks, epoll);
        }

        let mut total_written = 0usize;
        match self.try_write_inner(src, atomic, direct, thread, tasks, epoll) {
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
            match self.try_write_inner(&src[total_written..], atomic, direct, thread, tasks, epoll)
            {
                Ok(n) => {
                    total_written += n;
                    if total_written == src.len() {
                        break Ok(total_written);
                    }
                    continue;
                }
                Err(Errno::EAGAIN) => {}
                Err(Errno::EPIPE) if total_written > 0 => {
                    let _ = tasks.queue_task_signal(task, SIGPIPE, SigInfo::default(), thread);
                    break Ok(total_written);
                }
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

    /// Close `end`, returning `true` if both ends have now reached zero references and
    /// the pipe should be destroyed. Wakes go onto `deferred`.
    fn close_end(
        &self,
        end: u64,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        deferred: &mut DeferredList,
    ) -> bool {
        let _guard = self.lock.write();
        let mut inner = self.inner.lock().unwrap();
        if reads(end) {
            inner.readers = inner.readers.saturating_sub(1);
            if inner.readers == 0 {
                let _ = tasks.wait_table().notify(
                    self.write_wq,
                    PollEvents::ERR.bits(),
                    thread,
                    deferred,
                );
            }
        }
        if writes(end) {
            inner.writers = inner.writers.saturating_sub(1);
            if inner.writers == 0 {
                let _ = tasks.wait_table().notify(
                    self.read_wq,
                    (PollEvents::HUP | PollEvents::IN | PollEvents::RDNORM).bits(),
                    thread,
                    deferred,
                );
            }
        }
        inner.readers == 0 && inner.writers == 0
    }

    /// Count a FIFO open of `end` and wake blocked openers of the other end. Returns the
    /// description's `backend_aux` and the partner counter to wait on when a blocking
    /// open found no partner.
    /// `reopen` counts one more end of a pipe that must still have one: once its
    /// last end closed it is being destroyed (`ENOENT`).
    fn fifo_open(
        &self,
        end: u64,
        nonblock: bool,
        reopen: bool,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        deferred: &mut DeferredList,
    ) -> Result<(u64, Option<u64>), Errno> {
        let _guard = self.lock.write();
        let mut inner = self.inner.lock().unwrap();
        if reopen && inner.readers == 0 && inner.writers == 0 {
            return Err(Errno::ENOENT);
        }
        if end == PIPE_END_WRITE && nonblock && inner.readers == 0 {
            return Err(Errno::ENXIO);
        }
        if reads(end) {
            inner.readers += 1;
            inner.r_counter += 1;
        }
        if writes(end) {
            inner.writers += 1;
            inner.w_counter += 1;
        }
        for q in [self.read_wq, self.write_wq] {
            let events =
                (PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM).bits();
            let _ = tasks.wait_table().notify(q, events, thread, deferred);
        }
        let partnerless = match end {
            PIPE_END_READ => inner.writers == 0,
            PIPE_END_WRITE => inner.readers == 0,
            _ => false,
        };
        if !partnerless {
            return Ok((end, None));
        }
        if !nonblock {
            return Ok((end, Some(inner.partner_counter(end))));
        }
        let aux = if end == PIPE_END_READ {
            end | ((inner.w_counter + 1) << 2)
        } else {
            end
        };
        Ok((aux, None))
    }

    fn partner_counter(&self, end: u64) -> u64 {
        let _guard = self.lock.read();
        self.inner.lock().unwrap().partner_counter(end)
    }

    /// Give up a blocked FIFO open of `end` unless the partner arrived after `seen`.
    /// Returns `(kept, unused)`: `kept` keeps the open; otherwise its count is undone and
    /// `unused` says no end is open any more.
    fn fifo_abandon(&self, end: u64, seen: u64) -> (bool, bool) {
        let _guard = self.lock.write();
        let mut inner = self.inner.lock().unwrap();
        if inner.partner_counter(end) != seen {
            return (true, false);
        }
        if end == PIPE_END_READ {
            inner.readers -= 1;
        } else {
            inner.writers -= 1;
        }
        (false, inner.readers == 0 && inner.writers == 0)
    }
}

/// Forget FIFO `key` only while it still names `pipe_id`, not a newer pipe of the same inode.
fn remove_fifo(fifos: &mut HashMap<FifoKey, u64>, key: FifoKey, pipe_id: u64) {
    if fifos.get(&key) == Some(&pipe_id) {
        fifos.remove(&key);
    }
}

/// Registry of live kernel pipes, implementing [`FileOps`] for [`crate::FileKind::PIPE`].
pub struct PipeStore {
    next_id: AtomicU64,
    pipes: RwLock<HashMap<u64, Arc<Pipe>>>,
    /// Live FIFO pipes by inode. Held across a FIFO's open count changes so an opener
    /// never finds a pipe whose last user is concurrently destroying it.
    fifos: Mutex<HashMap<FifoKey, u64>>,
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
}

impl PipeStore {
    pub fn new(tasks: Arc<TaskTables>, epoll: Arc<EpollRegistry>) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            pipes: RwLock::new(HashMap::new()),
            fifos: Mutex::new(HashMap::new()),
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
        self.alloc_pipe(thread, capacity, None).map(|p| p.id)
    }

    fn alloc_pipe(
        &self,
        thread: &RegisteredThread,
        capacity: usize,
        fifo: Option<FifoKey>,
    ) -> Result<Arc<Pipe>, Errno> {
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
        let pipe = Arc::new(Pipe::new(id, fifo, cap, read_wq, write_wq));
        self.pipes.write().unwrap().insert(id, Arc::clone(&pipe));
        Ok(pipe)
    }

    /// Open `end` of the FIFO `key`, creating its pipe on first open (`ENXIO` for a
    /// non-blocking write open without readers).
    pub fn fifo_open(
        &self,
        thread: &RegisteredThread,
        key: FifoKey,
        end: u64,
        nonblock: bool,
    ) -> Result<FifoOpen, Errno> {
        let mut deferred = DeferredList::new();
        let res = {
            let mut fifos = self.fifos.lock().unwrap();
            let existing = fifos.get(&key).and_then(|id| self.get(*id));
            let pipe = match existing {
                Some(p) => p,
                None if end == PIPE_END_WRITE && nonblock => return Err(Errno::ENXIO),
                None => {
                    let p = self.alloc_pipe(thread, DEFAULT_PIPE_CAPACITY, Some(key))?;
                    fifos.insert(key, p.id);
                    p
                }
            };
            pipe.fifo_open(end, nonblock, false, thread, &self.tasks, &mut deferred)
                .map(|(backend_aux, wait_for_partner)| FifoOpen {
                    pipe_id: pipe.id,
                    backend_aux,
                    wait_for_partner,
                })
        };
        self.epoll.drain_deferred(thread, &mut deferred);
        res
    }

    /// Block a FIFO open of `end` (`PIPE_END_READ` or `PIPE_END_WRITE`) until the other end
    /// is opened after `seen`. An interrupted wait (`EINTR`, or `ERESTARTNOINTR` for
    /// stop-the-world) has undone this open's count, so restarting the open from scratch
    /// repeats no side effect.
    pub fn wait_fifo_partner(
        &self,
        pipe_id: u64,
        end: u64,
        seen: u64,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::ENXIO)?;
        let queue = if end == PIPE_END_READ {
            pipe.read_wq
        } else {
            pipe.write_wq
        };
        let task = owner.handle();
        let entry = self
            .tasks
            .wait_table()
            .attach(queue, WakeKind::Task { task }, 0, 0, thread)
            .map_err(host_to_errno);
        let interrupted = match entry {
            Err(e) => e,
            Ok(entry) => {
                let guard = TaskWaitGuard::new(&self.tasks, queue, entry);
                let res = loop {
                    let ticket = self.tasks.prepare_wait(task);
                    if pipe.partner_counter(end) != seen {
                        break Ok(());
                    }
                    match self.tasks.wait_with_ticket(
                        owner,
                        thread,
                        ticket,
                        WaitKind::Interruptible,
                        None,
                    ) {
                        WaitResult::Woken | WaitResult::TimedOut => continue,
                        WaitResult::InterruptedBySignal => break Err(Errno::EINTR),
                        WaitResult::InterruptedByStop => break Err(Errno::ERESTARTNOINTR),
                    }
                };
                guard.detach(thread);
                match res {
                    Ok(()) => return Ok(()),
                    Err(e) => e,
                }
            }
        };
        let destroy = {
            let mut fifos = self.fifos.lock().unwrap();
            let (kept, unused) = pipe.fifo_abandon(end, seen);
            if kept {
                return Ok(());
            }
            if unused && let Some(key) = pipe.fifo {
                remove_fifo(&mut fifos, key, pipe_id);
            }
            unused
        };
        if destroy {
            self.destroy_pipe(pipe_id, thread);
        }
        Err(interrupted)
    }

    /// Count one more open description of `end` of the live pipe `pipe_id` without
    /// blocking or `ENXIO` (reopening an anonymous pipe through `/proc/<pid>/fd/N`).
    pub fn open_end(&self, pipe_id: u64, end: u64, thread: &RegisteredThread) -> Result<(), Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::ENOENT)?;
        let mut deferred = DeferredList::new();
        let res = {
            let _fifos = pipe.fifo.map(|_| self.fifos.lock().unwrap());
            pipe.fifo_open(end, false, true, thread, &self.tasks, &mut deferred)
                .map(|_| ())
        };
        self.epoll.drain_deferred(thread, &mut deferred);
        res
    }

    /// Drop one open file description's reference to `end` of `pipe_id`.
    pub(crate) fn release_end(&self, pipe_id: u64, end: u64, thread: &RegisteredThread) {
        let Some(pipe) = self.get(pipe_id) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let destroy = match pipe.fifo {
            None => pipe.close_end(end, thread, &self.tasks, &mut deferred),
            Some(key) => {
                let mut fifos = self.fifos.lock().unwrap();
                let destroy = pipe.close_end(end, thread, &self.tasks, &mut deferred);
                if destroy {
                    remove_fifo(&mut fifos, key, pipe_id);
                }
                destroy
            }
        };
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        if destroy {
            self.destroy_pipe(pipe_id, thread);
        }
    }

    /// Validate `pipe2(2)` flags (`O_NONBLOCK | O_CLOEXEC | O_DIRECT` only).
    #[inline]
    pub fn validate_pipe_flags(flags: u32) -> Result<OpenFlags, Errno> {
        if (flags & !(O_NONBLOCK | O_CLOEXEC | O_DIRECT)) != 0 {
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
        if !reads(end) || !flags.is_readable() {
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
        if !writes(end) || !flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.write_blocking_with_mode(
            data,
            flags.contains(OpenFlags::NONBLOCK),
            flags.contains(OpenFlags::DIRECT),
            owner,
            thread,
            &self.tasks,
            &self.epoll,
        )
    }

    /// Non-blocking peek of buffered bytes from `pipe_id` without consuming them (`tee(2)`).
    pub fn try_peek(&self, pipe_id: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.try_peek(dst)
    }

    /// Wait until `pipe_id` has at least `min_space` writable bytes, or return `EPIPE`/`EAGAIN`.
    pub fn wait_writable(
        &self,
        pipe_id: u64,
        min_space: usize,
        nonblock: bool,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.wait_writable(min_space, nonblock, owner, thread, &self.tasks)
    }

    /// Query `F_GETPIPE_SZ` for `pipe_id`.
    pub fn get_size(&self, pipe_id: u64) -> Result<usize, Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        Ok(pipe.capacity())
    }

    /// Query writable free space in `pipe_id`, or `Err(Errno::EPIPE)` when all readers have closed.
    pub fn writable_bytes(&self, pipe_id: u64) -> Result<usize, Errno> {
        let pipe = self.get(pipe_id).ok_or(Errno::EBADF)?;
        pipe.writable_bytes()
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
        if let Some(key) = pipe.fifo {
            let mut fifos = self.fifos.lock().unwrap();
            if fifos.get(&key).copied() == Some(pipe_id) {
                fifos.remove(&key);
            }
        }
        self.tasks.wait_table().destroy_queue(pipe.read_wq, thread);
        self.tasks.wait_table().destroy_queue(pipe.write_wq, thread);
    }

    /// Snapshot pipe buffer contents, capacity, FIFO identity, and counters for VFS snapshotting.
    pub(crate) fn snapshot_pipe(&self, pipe_id: u64) -> Option<PipeSnapshotState> {
        let pipe = self.get(pipe_id)?;
        let _guard = pipe.lock.read();
        let inner = pipe.inner.lock().unwrap();
        let cap = inner.ring.capacity();
        let len = inner.ring.len();
        let mut data = vec![0u8; len];
        if len > 0 {
            let first = (cap - inner.ring.head).min(len);
            data[..first]
                .copy_from_slice(&inner.ring.buf[inner.ring.head..inner.ring.head + first]);
            let second = len - first;
            if second > 0 {
                data[first..len].copy_from_slice(&inner.ring.buf[..second]);
            }
        }
        Some(PipeSnapshotState {
            capacity: cap,
            data,
            fifo_key: pipe.fifo,
            r_counter: inner.r_counter,
            w_counter: inner.w_counter,
        })
    }

    /// Restore a pipe (anonymous or FIFO) with exact capacity, unread bytes, open end counts,
    /// and counters for VFS snapshot restore.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore_pipe(
        &self,
        thread: &RegisteredThread,
        capacity: usize,
        data: &[u8],
        fifo: Option<FifoKey>,
        readers: u32,
        writers: u32,
        r_counter: u64,
        w_counter: u64,
    ) -> Result<u64, Errno> {
        let pipe = self.alloc_pipe(thread, capacity, fifo)?;
        {
            let _guard = pipe.lock.write();
            let mut inner = pipe.inner.lock().unwrap();
            let written = inner.ring.write_from(data);
            if written != data.len() {
                drop(inner);
                drop(_guard);
                self.destroy_pipe(pipe.id, thread);
                return Err(Errno::EINVAL);
            }
            inner.readers = readers;
            inner.writers = writers;
            inner.r_counter = r_counter;
            inner.w_counter = w_counter;
        }
        if let Some(key) = fifo {
            self.fifos.lock().unwrap().insert(key, pipe.id);
        }
        Ok(pipe.id)
    }
}

/// Internal snapshot view of a live [`Pipe`].
pub(crate) struct PipeSnapshotState {
    pub capacity: usize,
    pub data: Vec<u8>,
    pub fifo_key: Option<FifoKey>,
    pub r_counter: u64,
    pub w_counter: u64,
}

impl FileOps for PipeStore {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !reads(ctx.backend_aux) || !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pipe.try_read(buf, ctx.thread, &self.tasks, &self.epoll)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !writes(ctx.backend_aux) || !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pipe = self.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pipe.try_write_direct(
            data,
            ctx.flags.contains(OpenFlags::DIRECT),
            ctx.thread,
            &self.tasks,
            &self.epoll,
        )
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
        self.release_end(ctx.backend_id, ctx.backend_aux, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        if let Some(fs) = ctx.fs {
            return fs.stat_inode(ctx.inode);
        }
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
            Some(pipe) => match ctx.backend_aux & PIPE_END_MASK {
                PIPE_END_READ => vec![pipe.read_wq],
                PIPE_END_WRITE => vec![pipe.write_wq],
                _ => vec![pipe.read_wq, pipe.write_wq],
            },
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicU8;

    use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, enter_scoped_host};
    use rvisor_kernel_table::QuiescenceDomain;

    use super::*;

    #[repr(C, align(4096))]
    struct Page([AtomicU8; 4096]);

    #[derive(Default)]
    struct UnitHost {
        next: AtomicU64,
        regions: Mutex<HashMap<RegionId, Vec<Page>>>,
    }

    impl Host for UnitHost {
        fn page_size(&self) -> usize {
            4096
        }
        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let pages: Vec<Page> = (0..len.div_ceil(4096))
                .map(|_| Page([const { AtomicU8::new(0) }; 4096]))
                .collect();
            let (base, len) = (pages.as_ptr().expose_provenance(), pages.len() * 4096);
            let id = RegionId(self.next.fetch_add(1, Ordering::Relaxed) + 1);
            self.regions.lock().unwrap().insert(id, pages);
            Ok(HostRegion { id, base, len })
        }
        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }
        fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions.lock().unwrap().remove(&region);
            Ok(())
        }
        fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
            Ok(())
        }
        fn dirty_pages(
            &self,
            _: RegionId,
            _: usize,
            _: usize,
            b: &mut [u64],
        ) -> Result<usize, HostError> {
            b.fill(0);
            Ok(0)
        }
        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0x5A);
            Ok(())
        }
        fn monotonic_nanos(&self) -> u64 {
            1_000
        }
        fn boottime_nanos(&self) -> u64 {
            1_000
        }
        fn realtime_nanos(&self) -> u64 {
            1_000
        }
        fn write_console(&self, _: &[u8]) {}
    }

    fn store() -> (Arc<PipeStore>, RegisteredThread) {
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let epoll = EpollRegistry::new(Arc::clone(&tasks));
        (PipeStore::new(tasks, epoll), quiescence.register())
    }

    /// An `open_end` between the last close deciding to destroy the pipe and the
    /// destruction must not count an end on it.
    #[test]
    fn open_end_refuses_a_pipe_whose_last_end_closed() {
        static HOST: OnceLock<UnitHost> = OnceLock::new();
        let _host = enter_scoped_host(HOST.get_or_init(UnitHost::default));
        let (store, thread) = store();
        let id = store.create_pipe(&thread).unwrap();
        store.open_end(id, PIPE_END_READ, &thread).unwrap();
        let pipe = store.get(id).unwrap();
        let mut deferred = DeferredList::new();
        for end in [PIPE_END_READ, PIPE_END_READ, PIPE_END_WRITE] {
            pipe.close_end(end, &thread, &store.tasks, &mut deferred);
        }
        store.epoll.drain_deferred(&thread, &mut deferred);
        assert_eq!(
            store.open_end(id, PIPE_END_WRITE, &thread),
            Err(Errno::ENOENT)
        );
        store.destroy_pipe(id, &thread);
        assert_eq!(
            store.open_end(id, PIPE_END_WRITE, &thread),
            Err(Errno::ENOENT)
        );
    }

    #[test]
    fn fifo_entry_is_removed_only_for_its_own_pipe() {
        let key = (7, 42);
        let mut fifos = HashMap::from([(key, 2u64)]);
        remove_fifo(&mut fifos, key, 1);
        assert_eq!(fifos.get(&key), Some(&2), "newer pipe of the inode kept");
        remove_fifo(&mut fifos, key, 2);
        assert!(fifos.is_empty());
    }
}
