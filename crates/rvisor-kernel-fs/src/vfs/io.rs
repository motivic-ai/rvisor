use super::Vfs;
use crate::abi::{Dirent, OpenFlags, PollEvents, SeekFrom, Stat};
use crate::fd_table::FdTable;
use crate::file::{FileDescMeta, PinnedFile};
use crate::fs::Filesystem;
use crate::memfs::SymlinkFileOps;
use crate::ops::{
    CallerFile, FileKind, FileOpContext, FileOps, GuestMemoryIo, IoctlFileContext, MmapRequest,
    ReadinessListener,
};
use crate::watch::FsWatchEventKind;
use core::sync::atomic::{AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FileDescription;
use rvisor_kernel_mm::DeviceMapping;
use rvisor_kernel_table::{Handle, RegisteredThread};
use std::sync::{Arc, Mutex};

impl Vfs {
    // -----------------------------------------------------------------------
    // File I/O dispatch through `FdTable` (lock-free `get_and_pin` -> `FileOps`)
    // -----------------------------------------------------------------------

    pub(super) fn with_file_ops<R>(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        f: impl FnOnce(&dyn FileOps, &FileOpContext<'_>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        struct UnpinGuard<'a> {
            vfs: &'a Vfs,
            thread: &'a RegisteredThread,
            pinned: Option<PinnedFile>,
        }
        impl Drop for UnpinGuard<'_> {
            fn drop(&mut self) {
                if let Some(pinned) = self.pinned.take() {
                    self.vfs.unpin_file(self.thread, pinned);
                }
            }
        }

        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let _unpin = UnpinGuard {
            vfs: self,
            thread,
            pinned: Some(pinned),
        };
        self.with_pinned_file_ops(thread, handle, f)
    }

    /// Dispatch a [`FileOps`] call directly on an already-pinned `Handle<FileDescription>`.
    pub fn with_pinned_file_ops<R>(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        f: impl FnOnce(&dyn FileOps, &FileOpContext<'_>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        let (meta, flags, fs) = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
            let flags = self.files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
            let fs = if meta.mount.is_valid() {
                self.mounts.get_fs_for_thread(thread, meta.mount)
            } else {
                None
            };
            (meta, flags, fs)
        };
        let kind = FileKind::from_raw(meta.kind);
        let ops_arc;
        let ops: &dyn FileOps = if flags.contains(OpenFlags::PATH) {
            // `O_PATH` descriptors never open the underlying device/FIFO/socket;
            // they only support path-level metadata (`fstat`) and reject I/O with `EBADF`.
            &SymlinkFileOps
        } else {
            ops_arc = self.ops.get(kind).ok_or(Errno::ENOSYS)?;
            ops_arc.as_ref()
        };
        let pin = thread.pin();
        let offset = self.files.offset_atomic(&pin, file).ok_or(Errno::EBADF)?;
        let ctx = FileOpContext {
            thread,
            file,
            kind,
            flags,
            mount: meta.mount,
            dentry: meta.dentry,
            inode: meta.inode,
            backend_id: meta.backend_id,
            backend_aux: meta.backend_aux,
            offset,
            fs: fs.as_ref(),
        };
        f(ops, &ctx)
    }

    pub fn read(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.read(ctx, buf)
        })
    }

    pub fn pread(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.pread(ctx, offset, buf)
        })
    }

    pub fn write(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let n = ops.write(ctx, data)?;
            if n > 0
                && self.watches.has_watchers()
                && is_watchable_write_kind(ctx.kind)
                && ctx.mount.is_valid()
                && ctx.dentry.is_valid()
            {
                self.emit_watch_dentry(
                    thread,
                    ctx.mount,
                    ctx.dentry,
                    FsWatchEventKind::Modified,
                    false,
                );
            }
            Ok(n)
        })
    }

    pub fn pwrite(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let n = ops.pwrite(ctx, offset, data)?;
            if n > 0
                && self.watches.has_watchers()
                && is_watchable_write_kind(ctx.kind)
                && ctx.mount.is_valid()
                && ctx.dentry.is_valid()
            {
                self.emit_watch_dentry(
                    thread,
                    ctx.mount,
                    ctx.dentry,
                    FsWatchEventKind::Modified,
                    false,
                );
            }
            Ok(n)
        })
    }

    pub fn lseek(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        whence: SeekFrom,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.lseek(ctx, whence)
        })
    }

    pub fn fstat(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<Stat, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| ops.stat(ctx))
    }

    pub fn readdir(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        max_entries: usize,
    ) -> Result<Vec<Dirent>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.readdir(ctx, max_entries)
        })
    }

    pub fn poll_readiness(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<PollEvents, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let ev = self
            .epoll
            .poll_file_readiness_raw(self, thread, pinned.handle(), 0, None);
        self.unpin_file(thread, pinned);
        Ok(ev)
    }

    /// Pin `fd`, extract its metadata/flags/offset/filesystem under a short epoch pin,
    /// then drop the epoch pin before invoking `f` with zero VFS/table locks held.
    pub(super) fn with_pinned_fd_meta<R>(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        f: impl FnOnce(
            Handle<FileDescription>,
            FileDescMeta,
            OpenFlags,
            u64,
            Option<&Arc<Filesystem>>,
        ) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        struct UnpinGuard<'a> {
            vfs: &'a Vfs,
            thread: &'a RegisteredThread,
            pinned: Option<PinnedFile>,
        }
        impl Drop for UnpinGuard<'_> {
            fn drop(&mut self) {
                if let Some(pinned) = self.pinned.take() {
                    self.vfs.unpin_file(self.thread, pinned);
                }
            }
        }

        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let _unpin = UnpinGuard {
            vfs: self,
            thread,
            pinned: Some(pinned),
        };
        let (meta, flags, offset_val, fs) = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, handle).ok_or(Errno::EBADF)?;
            let flags = self.files.status_flags(&pin, handle).ok_or(Errno::EBADF)?;
            let offset_val = self
                .files
                .offset_atomic(&pin, handle)
                .map_or(0, |a| a.load(Ordering::Acquire));
            let fs = if meta.mount.is_valid() {
                self.mounts.get_fs_for_thread(thread, meta.mount)
            } else {
                None
            };
            (meta, flags, offset_val, fs)
        };
        f(handle, meta, flags, offset_val, fs.as_ref())
    }

    /// Synchronize an open file descriptor (`fsync(2)` when `datasync == false`,
    /// `fdatasync(2)` when `datasync == true`).
    ///
    /// - Rejects invalid or `O_PATH` descriptors with `EBADF`.
    /// - Built-in `REGULAR`, `DIRECTORY`, `EXTENT_FILE`, and `MEMFD` return `Ok(())`
    ///   immediately on the lock-free fast path.
    /// - Custom kinds (`>= FileKind::CUSTOM_BASE`) dispatch to [`FileOps::fsync`]
    ///   strictly outside all VFS/table locks and with no quiescence epoch pin held
    ///   (returning `EINVAL` if no [`FileOps`] is registered or via the default).
    /// - Built-in non-syncable kinds (pipes, sockets, eventfd, epoll, procfs,
    ///   built-in devices) return `EINVAL`.
    pub fn fsync(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: i32,
        datasync: bool,
    ) -> Result<(), Errno> {
        let fd = u32::try_from(fd).map_err(|_| Errno::EBADF)?;
        self.with_pinned_fd_meta(
            thread,
            fd_table,
            fd,
            |handle, meta, flags, offset_val, fs| {
                if flags.contains(OpenFlags::PATH) {
                    return Err(Errno::EBADF);
                }
                match FileKind::from_raw(meta.kind) {
                    FileKind::REGULAR
                    | FileKind::DIRECTORY
                    | FileKind::EXTENT_FILE
                    | FileKind::MEMFD => Ok(()),
                    kind if kind.raw() >= FileKind::CUSTOM_BASE => {
                        let Some(ops) = self.ops.get(kind) else {
                            return Err(Errno::EINVAL);
                        };
                        let offset = AtomicU64::new(offset_val);
                        let op_ctx = FileOpContext {
                            thread,
                            file: handle,
                            kind,
                            flags,
                            mount: meta.mount,
                            dentry: meta.dentry,
                            inode: meta.inode,
                            backend_id: meta.backend_id,
                            backend_aux: meta.backend_aux,
                            offset: &offset,
                            fs,
                        };
                        ops.fsync(&op_ctx, datasync)
                    }
                    _ => Err(Errno::EINVAL),
                }
            },
        )
    }

    pub fn ioctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        cmd: u64,
        arg: u64,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.ioctl(ctx, cmd, arg)
        })
    }

    /// [`Self::ioctl`] with the caller's guest memory, descriptor table, and offline
    /// round-trip bracket, for devices that copy a parameter block (which may name
    /// other descriptors of the caller) and wait on a host backend.
    ///
    /// Keeps the target open file description pinned, drops the epoch pin before
    /// invoking [`FileOps::ioctl_with_memory`], and hands `&mut RegisteredThread` to
    /// the [`GuestMemoryIo`] context so the device can call `mem.pin_fd(..)` while
    /// online and bracket blocking host round trips with `mem.while_offline(..)`.
    pub fn ioctl_with_memory(
        &self,
        thread: &mut RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let meta_res = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, handle);
            let flags = self.files.status_flags(&pin, handle);
            match (meta, flags) {
                (Some(meta), Some(flags)) => {
                    let fs = if meta.mount.is_valid() {
                        self.mounts.get_fs_for_thread(thread, meta.mount)
                    } else {
                        None
                    };
                    Ok((meta, flags, fs))
                }
                _ => Err(Errno::EBADF),
            }
        };
        let (meta, flags, fs) = match meta_res {
            Ok(v) => v,
            Err(e) => {
                self.unpin_file(thread, pinned);
                return Err(e);
            }
        };
        if flags.contains(OpenFlags::PATH) {
            self.unpin_file(thread, pinned);
            return Err(Errno::EBADF);
        }
        let kind = FileKind::from_raw(meta.kind);
        let Some(ops) = self.ops.get(kind) else {
            self.unpin_file(thread, pinned);
            return Err(Errno::ENOSYS);
        };
        if kind.raw() < FileKind::CUSTOM_BASE {
            let res =
                self.with_pinned_file_ops(thread, handle, |ops, ctx| ops.ioctl(ctx, cmd, arg));
            self.unpin_file(thread, pinned);
            return res;
        }

        struct Caller<'a> {
            vfs: &'a Vfs,
            thread: Mutex<&'a mut RegisteredThread>,
            fd_table: &'a FdTable,
            mem: &'a dyn GuestMemoryIo,
            pins: Mutex<Vec<PinnedFile>>,
            target: Option<PinnedFile>,
        }
        impl GuestMemoryIo for Caller<'_> {
            fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
                self.mem.copy_in(addr, dst)
            }
            fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
                self.mem.copy_out(addr, src)
            }
            fn pin_backing(
                &self,
                addr: u64,
                len: u64,
                write: bool,
            ) -> Result<crate::ops::PinnedBacking, Errno> {
                self.mem.pin_backing(addr, len, write)
            }
            fn pin_fd(&self, fd: u32) -> Result<CallerFile, Errno> {
                let thread = self
                    .thread
                    .try_lock()
                    .expect("GuestMemoryIo::pin_fd must be called online (outside while_offline)");
                let files = &self.vfs.files;
                let pinned = self.fd_table.get_and_pin(&thread, files, fd)?;
                let file = pinned.handle();
                self.pins.lock().unwrap().push(pinned);
                let pin = thread.pin();
                let meta = files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
                let flags = files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
                // As `fget`: an `O_PATH` description names no open device.
                if flags.contains(OpenFlags::PATH) {
                    return Err(Errno::EBADF);
                }
                Ok(CallerFile {
                    kind: FileKind::from_raw(meta.kind),
                    flags,
                    backend_id: meta.backend_id,
                    backend_aux: meta.backend_aux,
                })
            }
            fn run_offline(&self, f: &mut dyn FnMut()) {
                let mut thread = self
                    .thread
                    .try_lock()
                    .expect("nested GuestMemoryIo::while_offline is not supported");
                thread.while_offline(f);
            }
        }
        // Dropped after `ops.ioctl_with_memory` returns, so any last unpin runs outside the call.
        impl Drop for Caller<'_> {
            fn drop(&mut self) {
                let thread = self.thread.get_mut().unwrap_or_else(|e| e.into_inner());
                for pinned in self
                    .pins
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain(..)
                {
                    self.vfs.unpin_file(thread, pinned);
                }
                if let Some(target) = self.target.take() {
                    self.vfs.unpin_file(thread, target);
                }
            }
        }

        let caller = Caller {
            vfs: self,
            thread: Mutex::new(thread),
            fd_table,
            mem,
            pins: Mutex::new(Vec::new()),
            target: Some(pinned),
        };
        let ioctl_ctx = IoctlFileContext {
            file: handle,
            kind,
            flags,
            mount: meta.mount,
            dentry: meta.dentry,
            inode: meta.inode,
            backend_id: meta.backend_id,
            backend_aux: meta.backend_aux,
            fs: fs.as_ref(),
        };
        ops.ioctl_with_memory(&ioctl_ctx, cmd, arg, &caller)
    }

    /// [`FileOps::mmap`] of descriptor `fd`: the device mapping its file grants `req`,
    /// named by the file's path unless the device named it.
    pub fn mmap_device(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        req: &MmapRequest,
    ) -> Result<DeviceMapping, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let mut map = ops.mmap(ctx, req)?;
            if map.path.is_none() {
                let path = self
                    .mounts
                    .resolve_dentry_path(thread, ctx.mount, ctx.dentry);
                map.path = path.map(Arc::from);
            }
            Ok(map)
        })
    }

    pub fn register_waiter(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            ops.register_waiter(ctx, listener)
        })
    }

    pub fn unregister_waiter(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        token: u64,
    ) -> Result<(), Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            ops.unregister_waiter(ctx, token);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // FD table lifecycle helpers (flush & release strictly outside FdTable lock)
    // -----------------------------------------------------------------------

    pub fn dup(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
    ) -> Result<u32, Errno> {
        fd_table.dup_from(thread, &self.files, old_fd, 0, false)
    }

    pub fn dup2(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
        new_fd: u32,
    ) -> Result<u32, Errno> {
        let (fd, replaced) = fd_table.dup2(thread, &self.files, old_fd, new_fd)?;
        if let Some(old_file) = replaced {
            let _ = self.close_file(thread, fd_table, old_file);
        }
        Ok(fd)
    }

    pub fn dup3(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
        new_fd: u32,
        flags: u32,
    ) -> Result<u32, Errno> {
        let (fd, replaced) = fd_table.dup3(thread, &self.files, old_fd, new_fd, flags)?;
        if let Some(old_file) = replaced {
            let _ = self.close_file(thread, fd_table, old_file);
        }
        Ok(fd)
    }

    /// Close `fd`: removes it from `fd_table`, drops `LockLevel::FdTable`, runs
    /// `FileOps::flush` (propagating flush error to caller), then unpins/releases.
    pub fn close(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(), Errno> {
        let file = fd_table.remove_fd(fd)?;
        self.close_file(thread, fd_table, file)
    }

    /// Release what one fd held on `file`: the table's POSIX locks on it, then flush and unpin.
    fn close_file(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        file: Handle<FileDescription>,
    ) -> Result<(), Errno> {
        self.release_posix_locks(thread, fd_table, file);
        let res = self.files.flush(thread, &self.mounts, &self.ops, file);
        let _ = self
            .files
            .unpin_and_release(thread, &self.mounts, &self.ops, file);
        res
    }

    /// Close all `FD_CLOEXEC` descriptors in `fd_table` (on `execve`).
    pub fn close_on_exec(&self, thread: &RegisteredThread, fd_table: &FdTable) -> usize {
        let files = fd_table.take_close_on_exec();
        let count = files.len();
        for f in files {
            let _ = self.close_file(thread, fd_table, f);
        }
        count
    }

    /// Close all descriptors in `fd_table` (on process exit).
    pub fn close_all_fds(&self, thread: &RegisteredThread, fd_table: &FdTable) {
        for f in fd_table.drain_all() {
            let _ = self.close_file(thread, fd_table, f);
        }
    }

    /// Clone `fd_table` for `fork(2)`.
    pub fn clone_fd_table(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
    ) -> Result<Arc<FdTable>, Errno> {
        fd_table.clone_table(thread, &self.files)
    }
}

#[inline]
pub(super) fn is_watchable_write_kind(kind: FileKind) -> bool {
    matches!(kind, FileKind::REGULAR | FileKind::EXTENT_FILE) || kind.raw() >= FileKind::CUSTOM_BASE
}
