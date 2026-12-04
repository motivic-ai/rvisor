//! Registry of live kernel pipes ([`PipeStore`]) and its [`FileOps`] implementation.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Task, WaitQueue};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{O_CLOEXEC, O_DIRECT, O_NONBLOCK, OpenFlags, PollEvents, S_IFIFO, Stat};
use crate::epoll::EpollRegistry;
use crate::ops::{FileOpContext, FileOps};
use crate::pty::FIONREAD;

use super::pipe_obj::Pipe;
use super::{
    DEFAULT_PIPE_CAPACITY, FifoKey, FifoOpen, MAX_PIPE_CAPACITY, MIN_PIPE_CAPACITY, PIPE_BUF,
    PIPE_END_MASK, PIPE_END_READ, PIPE_END_WRITE, PipeSnapshotState, TaskWaitGuard, reads, writes,
};

/// Forget FIFO `key` only while it still names `pipe_id`, not a newer pipe of the same inode.
pub(super) fn remove_fifo(fifos: &mut HashMap<FifoKey, u64>, key: FifoKey, pipe_id: u64) {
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
    pub(super) tasks: Arc<TaskTables>,
    pub(super) epoll: Arc<EpollRegistry>,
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
            .map_err(HostError::to_errno)?;
        let write_wq = match self.tasks.wait_table().create_queue(thread) {
            Ok(q) => q,
            Err(e) => {
                self.tasks.wait_table().destroy_queue(read_wq, thread);
                return Err(e.to_errno());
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
            .map_err(HostError::to_errno);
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
