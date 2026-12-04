use super::Vfs;
use super::io::is_watchable_write_kind;
use crate::abi::{O_DIRECT, O_NONBLOCK, OpenFlags};
use crate::devfs::CHAR_DEV_PTMX;
use crate::epoll::{
    EPOLL_CLOEXEC, EpollEvent, EpollRegistry, EpollWaitOutcome, PollFd, PollOutcome, SelectReady,
    poll_fds, select_fds,
};
use crate::eventfd::{EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, EventFdStore};
use crate::fd_table::FdTable;
use crate::file::{FileDescSpec, PinnedFile};
use crate::mount::PinnedPath;
use crate::ops::FileKind;
use crate::pipe::{PIPE_END_READ, PIPE_END_WRITE, PipeStore};
use crate::pty::{PtyIoctl, PtyIoctlResult};
use crate::signalfd::{SFD_CLOEXEC, SFD_NONBLOCK, SignalFdStore};
use crate::walk::LookupFlags;
use crate::watch::FsWatchEventKind;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::Deadline;

impl Vfs {
    // -----------------------------------------------------------------------
    // M2 IPC: Pipes, EventFd, Epoll, Poll/Select, PTY ioctls & Blocking I/O
    // -----------------------------------------------------------------------

    /// Create an anonymous POSIX pipe pair `(read_file, write_file)` (`flags: O_NONBLOCK | O_CLOEXEC`).
    pub fn create_pipe_files(
        &self,
        thread: &RegisteredThread,
        flags: u32,
    ) -> Result<(PinnedFile, PinnedFile), Errno> {
        let parsed = PipeStore::validate_pipe_flags(flags)?;
        let pipe_flags = OpenFlags::from_bits(parsed.bits() & (O_NONBLOCK | O_DIRECT));
        let pipe_id = self.pipes.create_pipe(thread)?;

        let read_file = match self.create_anon_file(
            thread,
            FileKind::PIPE,
            OpenFlags::RDONLY | pipe_flags,
            pipe_id,
            PIPE_END_READ,
        ) {
            Ok(f) => f,
            Err(e) => {
                self.pipes.destroy_pipe(pipe_id, thread);
                return Err(e);
            }
        };
        let write_file = match self.create_anon_file(
            thread,
            FileKind::PIPE,
            OpenFlags::WRONLY | pipe_flags,
            pipe_id,
            PIPE_END_WRITE,
        ) {
            Ok(f) => f,
            Err(e) => {
                // Destroy read end + decrement writers cleanly so pipe does not leak.
                self.unpin_file(thread, read_file);
                self.pipes.destroy_pipe(pipe_id, thread);
                return Err(e);
            }
        };
        Ok((read_file, write_file))
    }

    /// Create a POSIX pipe pair and install `(read_fd, write_fd)` into `fd_table` (`pipe2`).
    pub fn create_pipe(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        flags: u32,
    ) -> Result<(u32, u32), Errno> {
        let parsed = PipeStore::validate_pipe_flags(flags)?;
        let cloexec = parsed.contains(OpenFlags::CLOEXEC);
        let (read_file, write_file) = self.create_pipe_files(thread, flags)?;

        let rfd = match fd_table.alloc_fd(read_file.handle(), cloexec) {
            Ok(fd) => fd,
            Err(e) => {
                self.unpin_file(thread, read_file);
                self.unpin_file(thread, write_file);
                return Err(e);
            }
        };
        match fd_table.alloc_fd(write_file.handle(), cloexec) {
            Ok(wfd) => Ok((rfd, wfd)),
            Err(e) => {
                let _ = self.close(thread, fd_table, rfd);
                self.unpin_file(thread, write_file);
                Err(e)
            }
        }
    }

    /// Query pipe buffer capacity (`fcntl(F_GETPIPE_SZ)`).
    pub fn pipe_get_size(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if ctx.kind != FileKind::PIPE {
                return Err(Errno::EINVAL);
            }
            self.pipes.get_size(ctx.backend_id)
        })
    }

    /// Resize pipe buffer capacity (`fcntl(F_SETPIPE_SZ)`).
    pub fn pipe_set_size(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        requested: usize,
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if ctx.kind != FileKind::PIPE {
                return Err(Errno::EINVAL);
            }
            self.pipes.set_size(ctx.backend_id, requested, thread)
        })
    }

    /// Create an `eventfd2` descriptor and install it into `fd_table`.
    pub fn create_eventfd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        initval: u32,
        flags: u32,
    ) -> Result<u32, Errno> {
        EventFdStore::validate_flags(flags)?;
        let semaphore = (flags & EFD_SEMAPHORE) != 0;
        let id = self.eventfds.create(thread, initval, semaphore)?;
        let mut open_flags = OpenFlags::RDWR;
        if (flags & EFD_NONBLOCK) != 0 {
            open_flags |= OpenFlags::NONBLOCK;
        }
        if (flags & EFD_CLOEXEC) != 0 {
            open_flags |= OpenFlags::CLOEXEC;
        }
        match self.create_anon_fd(thread, fd_table, FileKind::EVENTFD, open_flags, id, 0) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.eventfds.destroy(id, thread);
                Err(e)
            }
        }
    }

    /// Create (`fd == -1`) or update (`fd >= 0`) a Linux `signalfd4(2)` file descriptor.
    pub fn signalfd4(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        owner: &PrivateOwner<Task>,
        fd: i32,
        mask: SigSet,
        flags: u32,
    ) -> Result<u32, Errno> {
        SignalFdStore::validate_flags(flags)?;
        if fd == -1 {
            let task = owner.handle();
            let tg = self
                .tasks
                .task_meta(thread, task)
                .ok_or(Errno::ESRCH)?
                .thread_group;
            let id = self.signalfds.create(task, tg, mask);
            let mut open_flags = OpenFlags::RDWR;
            if (flags & SFD_NONBLOCK) != 0 {
                open_flags |= OpenFlags::NONBLOCK;
            }
            if (flags & SFD_CLOEXEC) != 0 {
                open_flags |= OpenFlags::CLOEXEC;
            }
            match self.create_anon_fd(thread, fd_table, FileKind::SIGNALFD, open_flags, id, 0) {
                Ok(new_fd) => Ok(new_fd),
                Err(e) => {
                    self.signalfds.destroy(id);
                    Err(e)
                }
            }
        } else {
            let fd_u32 = u32::try_from(fd).map_err(|_| Errno::EBADF)?;
            let task = owner.handle();
            let caller = self
                .tasks
                .task_meta(thread, task)
                .map(|m| (task, m.thread_group));
            let pinned = fd_table.get_and_pin(thread, &self.files, fd_u32)?;
            let meta = {
                let pin = thread.pin();
                self.files.meta_lockfree(&pin, pinned.handle())
            };
            let res = match meta {
                Some(m) if FileKind::from_raw(m.kind) == FileKind::SIGNALFD => self
                    .signalfds
                    .update_mask(m.backend_id, mask, caller, thread)
                    .map(|()| fd_u32),
                Some(_) => Err(Errno::EINVAL),
                None => Err(Errno::EBADF),
            };
            self.unpin_file(thread, pinned);
            res
        }
    }

    /// Create an `epoll_create1` descriptor and install it into `fd_table`.
    pub fn epoll_create1(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        flags: u32,
    ) -> Result<u32, Errno> {
        EpollRegistry::validate_create_flags(flags)?;
        let ep_id = self.epoll.create(thread)?;
        let mut open_flags = OpenFlags::RDWR;
        if (flags & EPOLL_CLOEXEC) != 0 {
            open_flags |= OpenFlags::CLOEXEC;
        }
        match self.create_anon_fd(thread, fd_table, FileKind::EPOLL, open_flags, ep_id, 0) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.epoll.release_instance(ep_id, thread);
                Err(e)
            }
        }
    }

    /// Execute `epoll_ctl(epfd, op, fd, event)`.
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_ctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
    ) -> Result<(), Errno> {
        self.epoll
            .epoll_ctl(self, thread, fd_table, epfd, op, fd, event)
    }

    /// Execute `epoll_ctl(epfd, op, fd, event)` in the calling task's context so
    /// task-relative descriptors (such as `signalfd`) evaluate initial readiness
    /// against the caller rather than their creator.
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_ctl_for_task(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        owner: &PrivateOwner<Task>,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
    ) -> Result<(), Errno> {
        let task = owner.handle();
        let caller = self
            .tasks
            .task_meta(thread, task)
            .map(|m| (task, m.thread_group));
        self.epoll
            .epoll_ctl_with_caller(self, thread, fd_table, epfd, op, fd, event, caller)
    }

    /// Execute `epoll_wait(epfd, out, deadline)` using [`rvisor_kernel_task::WaitKind::Interruptible`].
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_wait(
        &self,
        fd_table: &FdTable,
        epfd: u32,
        out: &mut [EpollEvent],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<EpollWaitOutcome, Errno> {
        self.epoll
            .epoll_wait(self, fd_table, epfd, out, deadline, owner, thread)
    }

    /// Execute `poll(2)` across `entries` using [`rvisor_kernel_task::WaitKind::Interruptible`].
    pub fn poll_fds(
        &self,
        fd_table: &FdTable,
        entries: &mut [PollFd],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<PollOutcome, Errno> {
        poll_fds(self, fd_table, entries, deadline, owner, thread)
    }

    /// Execute `select(2)` / `pselect6(2)` across read/write/except FD sets.
    #[allow(clippy::too_many_arguments)]
    pub fn select_fds(
        &self,
        fd_table: &FdTable,
        read_fds: &[u32],
        write_fds: &[u32],
        except_fds: &[u32],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<SelectReady, Errno> {
        select_fds(
            self, fd_table, read_fds, write_fds, except_fds, deadline, owner, thread,
        )
    }

    /// Execute a typed PTY `ioctl` (`TCGETS`, `TCSETS*`, `TIOCGWINSZ`, `TIOCSWINSZ`,
    /// `TIOCGPTN`, `TIOCSPTLCK`, `TIOCGPGRP`, `TIOCSPGRP`, `FIONREAD`).
    pub fn pty_ioctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        req: PtyIoctl,
    ) -> Result<PtyIoctlResult, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            match ctx.kind {
                FileKind::PTY_MASTER => self.ptys.ioctl_typed(ctx.backend_id, true, req, thread),
                FileKind::PTY_SLAVE => self.ptys.ioctl_typed(ctx.backend_id, false, req, thread),
                _ => Err(Errno::ENOTTY),
            }
        })
    }

    /// The PTY behind `fd` as `(pty_id, is_master)`; `ENOTTY` for any other file.
    pub fn pty_of_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(u64, bool), Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| match ctx.kind {
            _ if ctx.flags.contains(OpenFlags::PATH) => Err(Errno::EBADF),
            FileKind::PTY_MASTER => Ok((ctx.backend_id, true)),
            FileKind::PTY_SLAVE => Ok((ctx.backend_id, false)),
            _ => Err(Errno::ENOTTY),
        })
    }

    /// `TIOCGPTPEER`: open the slave end of the PTY master `master_fd` directly
    /// without traversing `/dev/pts/<n>`, installing a new descriptor in `fd_table`
    /// with `flags` (`O_RDWR`/`O_RDONLY`/`O_WRONLY`, `O_NONBLOCK`, `O_CLOEXEC`).
    ///
    /// Returns `(new_fd, pty_id)`.
    pub fn open_pty_peer(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        master_fd: u32,
        flags: OpenFlags,
    ) -> Result<(u32, u64), Errno> {
        let (pty_id, is_master) = self.pty_of_fd(thread, fd_table, master_fd)?;
        if !is_master {
            return Err(Errno::ENOTTY);
        }
        let pty_idx = self.ptys.open_slave(pty_id, false)?;
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        let status_flags = OpenFlags::from_bits(flags.status_bits() & !OpenFlags::PATH.bits());
        let spec = FileDescSpec {
            kind: FileKind::PTY_SLAVE,
            flags: status_flags,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id: pty_id,
            backend_aux: pty_idx as u64,
        };
        let file_h = match self.files.alloc(thread, spec) {
            Ok(h) => h,
            Err(e) => {
                self.ptys.release_slave(pty_id, thread);
                return Err(e);
            }
        };
        match fd_table.alloc_fd_from(0, file_h, cloexec) {
            Ok(new_fd) => Ok((new_fd, pty_id)),
            Err(e) => {
                self.unpin_file(thread, PinnedFile(file_h));
                Err(e)
            }
        }
    }

    /// Re-attach a master descriptor to an already-restored live PTY (used by
    /// the warden to rebuild `TtyConsole` over a restored console PTY without
    /// allocating a new PTY).
    pub fn open_restored_pty_master(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        pty_id: u64,
        flags: OpenFlags,
    ) -> Result<u32, Errno> {
        let (pty_idx, master_open) = self.ptys.pty_console_state(pty_id).ok_or(Errno::ENOENT)?;
        if !master_open {
            return Err(Errno::EIO);
        }
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        let status_flags = OpenFlags::from_bits(flags.status_bits() & !OpenFlags::PATH.bits());
        let pinned_ptmx = self.try_pin_ptmx(thread);
        let (mount, dentry, inode) = match pinned_ptmx {
            Some(ref p) => (p.mount, p.dentry, p.inode),
            None => (Handle::INVALID, Handle::INVALID, Handle::INVALID),
        };
        let spec = FileDescSpec {
            kind: FileKind::PTY_MASTER,
            flags: status_flags,
            mount,
            dentry,
            inode,
            backend_id: pty_id,
            backend_aux: pty_idx as u64,
        };
        let file_h = match self.files.alloc(thread, spec) {
            Ok(h) => h,
            Err(e) => {
                if let Some(p) = pinned_ptmx {
                    self.unpin_path(thread, p);
                }
                return Err(e);
            }
        };
        match fd_table.alloc_fd_from(0, file_h, cloexec) {
            Ok(new_fd) => Ok(new_fd),
            Err(e) => {
                self.unpin_file(thread, PinnedFile(file_h));
                Err(e)
            }
        }
    }

    pub(crate) fn try_pin_ptmx(&self, thread: &RegisteredThread) -> Option<PinnedPath> {
        if !self.mounts().root_mount().is_valid() {
            return None;
        }
        let ctx = self.create_root_fs_context(thread, 0).ok()?;
        let p = self
            .lookup_path(thread, ctx, b"/dev/ptmx", LookupFlags::FOLLOW_LAST_SYMLINK)
            .ok();
        self.unpin_fs_context(thread, ctx);
        let p = p?;
        let matches = self
            .mounts()
            .get_fs_for_thread(thread, p.mount)
            .and_then(|fs| fs.read_inode_meta(p.inode).ok())
            .is_some_and(|m| {
                m.file_kind == FileKind::CHAR_DEV.raw() && m.backend_id == CHAR_DEV_PTMX
            });
        if matches {
            Some(p)
        } else {
            self.unpin_path(thread, p);
            None
        }
    }

    /// Task-aware blocking read across all file kinds (blocks in `WaitKind::Interruptible`
    /// for pipes, PTYs, and eventfds when `O_NONBLOCK` is not set; falls back to `FileOps::read`
    /// for immediately-ready file kinds).
    pub fn read_blocking(
        &self,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let (meta, flags) = {
            let pin = thread.pin();
            let m = self.files.meta_lockfree(&pin, pinned.handle());
            let f = self.files.status_flags(&pin, pinned.handle());
            match (m, f) {
                (Some(m), Some(f)) => (m, f),
                _ => {
                    self.unpin_file(thread, pinned);
                    return Err(Errno::EBADF);
                }
            }
        };
        let res = if flags.contains(OpenFlags::PATH) {
            Err(Errno::EBADF)
        } else {
            match FileKind::from_raw(meta.kind) {
                FileKind::PIPE => self.pipes.read_blocking(
                    meta.backend_id,
                    meta.backend_aux,
                    flags,
                    buf,
                    owner,
                    thread,
                ),
                FileKind::EVENTFD => {
                    self.eventfds
                        .read_blocking(meta.backend_id, flags, buf, owner, thread)
                }
                FileKind::SIGNALFD => {
                    self.signalfds
                        .read_blocking(meta.backend_id, flags, buf, owner, thread)
                }
                FileKind::PTY_MASTER => {
                    self.ptys
                        .read_blocking(meta.backend_id, true, flags, buf, owner, thread)
                }
                FileKind::PTY_SLAVE => {
                    self.ptys
                        .read_blocking(meta.backend_id, false, flags, buf, owner, thread)
                }
                _ => self
                    .with_pinned_file_ops(thread, pinned.handle(), |ops, ctx| ops.read(ctx, buf)),
            }
        };
        self.unpin_file(thread, pinned);
        res
    }

    /// Task-aware blocking write across all file kinds (blocks in `WaitKind::Interruptible`
    /// for pipes, PTYs, and eventfds when `O_NONBLOCK` is not set; falls back to `FileOps::write`
    /// for immediately-ready file kinds).
    pub fn write_blocking(
        &self,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let (meta, flags) = {
            let pin = thread.pin();
            let m = self.files.meta_lockfree(&pin, pinned.handle());
            let f = self.files.status_flags(&pin, pinned.handle());
            match (m, f) {
                (Some(m), Some(f)) => (m, f),
                _ => {
                    self.unpin_file(thread, pinned);
                    return Err(Errno::EBADF);
                }
            }
        };
        let res = if flags.contains(OpenFlags::PATH) {
            Err(Errno::EBADF)
        } else {
            match FileKind::from_raw(meta.kind) {
                FileKind::PIPE => self.pipes.write_blocking(
                    meta.backend_id,
                    meta.backend_aux,
                    flags,
                    data,
                    owner,
                    thread,
                ),
                FileKind::EVENTFD => {
                    self.eventfds
                        .write_blocking(meta.backend_id, flags, data, owner, thread)
                }
                FileKind::PTY_MASTER => {
                    self.ptys
                        .write_blocking(meta.backend_id, true, flags, data, owner, thread)
                }
                FileKind::PTY_SLAVE => {
                    self.ptys
                        .write_blocking(meta.backend_id, false, flags, data, owner, thread)
                }
                _ => self
                    .with_pinned_file_ops(thread, pinned.handle(), |ops, ctx| ops.write(ctx, data)),
            }
        };
        if let Ok(n) = res
            && n > 0
            && self.watches.has_watchers()
            && is_watchable_write_kind(FileKind::from_raw(meta.kind))
            && meta.mount.is_valid()
            && meta.dentry.is_valid()
        {
            self.emit_watch_dentry(
                thread,
                meta.mount,
                meta.dentry,
                FsWatchEventKind::Modified,
                false,
            );
        }
        self.unpin_file(thread, pinned);
        res
    }
}
