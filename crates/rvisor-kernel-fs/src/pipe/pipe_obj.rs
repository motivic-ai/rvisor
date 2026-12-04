//! Per-pipe state, blocking/non-blocking read & write, capacity resizing, and FIFO open tracking.

use std::sync::Mutex;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGPIPE, SigInfo};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitQueue};
use rvisor_kernel_table::{DeferredList, GlobalLock, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::PollEvents;
use crate::epoll::EpollRegistry;
use crate::name::host_to_errno;

use super::buffer::PipeRing;
use super::{
    FifoKey, MAX_PIPE_CAPACITY, MIN_PIPE_CAPACITY, PIPE_BUF, PIPE_END_READ, PIPE_END_WRITE,
    TaskWaitGuard, reads, writes,
};

pub(super) struct PipeInner {
    pub(super) ring: PipeRing,
    pub(super) readers: u32,
    pub(super) writers: u32,
    /// Opens of each end so far (Linux `r_counter`/`w_counter`); a blocked FIFO open
    /// waits for its partner's counter to move.
    pub(super) r_counter: u64,
    pub(super) w_counter: u64,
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
    pub(super) id: u64,
    pub(super) fifo: Option<FifoKey>,
    pub(super) lock: GlobalLock,
    pub(super) inner: Mutex<PipeInner>,
    pub(super) read_wq: Handle<WaitQueue>,
    pub(super) write_wq: Handle<WaitQueue>,
}

impl Pipe {
    pub(super) fn new(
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
    pub(super) fn close_end(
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
    pub(super) fn fifo_open(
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

    pub(super) fn partner_counter(&self, end: u64) -> u64 {
        let _guard = self.lock.read();
        self.inner.lock().unwrap().partner_counter(end)
    }

    /// Give up a blocked FIFO open of `end` unless the partner arrived after `seen`.
    /// Returns `(kept, unused)`: `kept` keeps the open; otherwise its count is undone and
    /// `unused` says no end is open any more.
    pub(super) fn fifo_abandon(&self, end: u64, seen: u64) -> (bool, bool) {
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
