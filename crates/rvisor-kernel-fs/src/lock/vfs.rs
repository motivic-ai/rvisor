//! VFS entrypoints for advisory locks (`fcntl_lock`, `flock`, `release_posix_locks`),
//! dispatching either to the local [`super::FileLocks`] table or to a filesystem's
//! [`super::FileLockBackend`].

use core::sync::atomic::{Ordering, fence};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, Task};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};

use crate::abi::{OpenFlags, SEEK_CUR, SEEK_END, SEEK_SET};
use crate::fd_table::FdTable;
use crate::file::PinnedFile;
use crate::fs::Filesystem;
use crate::vfs::Vfs;

use super::{
    EOVERFLOW, F_GETLK, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW, F_RDLCK, F_SETLK, F_SETLKW,
    F_UNLCK, F_WRLCK, FileLockBackend, FileLockTarget, Flock, LOCK_EX, LOCK_MAND, LOCK_NB, LOCK_SH,
    LOCK_UN, LockKey, LockOwner, LockWaker, RangeRequest,
};

type ResolvedLockTarget = (
    LockKey,
    OpenFlags,
    Option<(FileLockTarget, Arc<dyn FileLockBackend>)>,
);

impl Vfs {
    /// Return a [`LockWaker`] that wakes parked [`super::FileLockOutcome::Contended`]
    /// waiters on `fs`.
    pub fn lock_waker(&self, fs: &Filesystem) -> LockWaker {
        self.locks().waker_for_space(fs.id().raw())
    }

    fn lock_target(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
    ) -> Result<ResolvedLockTarget, Errno> {
        let (meta, flags) = {
            let pin = thread.pin();
            let files = self.file_table();
            let meta = files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
            let flags = files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
            (meta, flags)
        };
        if meta.inode.is_valid() && meta.mount.is_valid() {
            let fs = self
                .mounts()
                .get_fs_for_thread(thread, meta.mount)
                .ok_or(Errno::EBADF)?;
            if let Some(backend) = fs.file_lock_backend() {
                let ino_meta = fs.read_inode_meta(meta.inode)?;
                let key = LockKey {
                    space: fs.id().raw(),
                    id: ino_meta.ino,
                };
                let target = FileLockTarget {
                    ino: ino_meta.ino,
                    backend_id: ino_meta.backend_id,
                    file,
                };
                return Ok((key, flags, Some((target, Arc::clone(backend)))));
            }
            let key = LockKey {
                space: fs.id().0,
                id: meta.inode.to_u64(),
            };
            Ok((key, flags, None))
        } else {
            let key = LockKey {
                space: u64::MAX - u64::from(meta.kind),
                id: meta.backend_id,
            };
            Ok((key, flags, None))
        }
    }

    /// Drop `fd_table`'s POSIX locks on the file behind `file` (any close of one of its fds).
    pub(crate) fn release_posix_locks(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        file: Handle<FileDescription>,
    ) {
        if !self.locks().any() {
            return;
        }
        let owner = LockOwner::Posix(fd_table.id());
        if let Ok((key, _, backend)) = self.lock_target(thread, file) {
            match backend {
                Some((target, backend)) => {
                    self.locks()
                        .release_backend_owner(key, target, owner, &backend);
                }
                None => self.locks().release_owner(key, owner),
            }
        }
    }

    /// `fcntl(2)` record locks (`F_GETLK`, `F_SETLK`, `F_SETLKW` and the `F_OFD_*`
    /// variants) on `fd`. `pid` is the caller's thread-group id. `F_GETLK` rewrites `fl`.
    #[allow(clippy::too_many_arguments)]
    pub fn fcntl_lock(
        &self,
        fd_table: &FdTable,
        fd: u32,
        cmd: i32,
        fl: &mut Flock,
        pid: i32,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let pinned = fd_table.get_and_pin(thread, self.file_table(), fd)?;
        let file = pinned.handle();
        let res = self.fcntl_lock_pinned(fd_table, fd, file, cmd, fl, pid, owner, thread);
        self.unpin_file(thread, pinned);
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn fcntl_lock_pinned(
        &self,
        fd_table: &FdTable,
        fd: u32,
        file: Handle<FileDescription>,
        cmd: i32,
        fl: &mut Flock,
        pid: i32,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let (key, flags, backend) = self.lock_target(thread, file)?;
        if flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let getlk = matches!(cmd, F_GETLK | F_OFD_GETLK);
        let queryable =
            matches!(fl.l_type, F_RDLCK | F_WRLCK) || (cmd == F_OFD_GETLK && fl.l_type == F_UNLCK);
        if getlk && !queryable {
            return Err(Errno::EINVAL);
        }
        let base = match i32::from(fl.l_whence) {
            SEEK_SET => 0,
            SEEK_CUR => self
                .file_table()
                .offset(&thread.pin(), file)
                .ok_or(Errno::EBADF)? as i64,
            SEEK_END => {
                let size = self
                    .with_pinned_file_ops(thread, file, |ops, ctx| ops.stat(ctx))?
                    .size;
                i64::try_from(size).map_err(|_| EOVERFLOW)?
            }
            _ => return Err(Errno::EINVAL),
        };
        let range = fl.range(base)?;
        let kind = match fl.l_type {
            F_RDLCK => Some(false),
            F_WRLCK => Some(true),
            F_UNLCK => None,
            _ => return Err(Errno::EINVAL),
        };
        let ofd = matches!(cmd, F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW);
        if ofd && fl.l_pid != 0 {
            return Err(Errno::EINVAL);
        }
        let (lock_owner, lock_pid) = if ofd {
            (LockOwner::File(file), -1)
        } else {
            (LockOwner::Posix(fd_table.id()), pid)
        };
        if getlk {
            let found = match backend {
                Some((target, ref backend)) => {
                    backend.test_range(target, range, kind, lock_owner)?
                }
                None => self.locks().test(key, range, kind, lock_owner),
            };
            match found {
                Some(c) => fl.report(&c),
                None => fl.l_type = F_UNLCK,
            }
            return Ok(());
        }
        match kind {
            Some(false) if !flags.is_readable() => return Err(Errno::EBADF),
            Some(true) if !flags.is_writable() => return Err(Errno::EBADF),
            _ => {}
        }
        let req = RangeRequest {
            range,
            kind,
            owner: lock_owner,
            pid: lock_pid,
        };
        let locks = self.locks();
        match backend {
            Some((target, ref backend)) => {
                if matches!(cmd, F_SETLKW | F_OFD_SETLKW) {
                    locks.set_backend_range_wait(key, target, backend, req, owner, thread)?;
                } else {
                    locks.set_backend_range(key, target, backend, req)?;
                }
                if !ofd && kind.is_some() && !Self::fd_still_refers(fd_table, fd, file) {
                    locks.release_backend_owner(key, target, lock_owner, backend);
                    return Err(Errno::EBADF);
                }
            }
            None => {
                if matches!(cmd, F_SETLKW | F_OFD_SETLKW) {
                    locks.set_wait(key, req, owner, thread)?;
                } else {
                    locks.set(key, req)?;
                }
                if !ofd && kind.is_some() && !Self::fd_still_refers(fd_table, fd, file) {
                    locks.release_owner(key, lock_owner);
                    return Err(Errno::EBADF);
                }
            }
        }
        Ok(())
    }

    /// Linux `fcntl_setlk` close race: a POSIX lock taken while another thread closed
    /// `fd` would otherwise outlive the close.
    fn fd_still_refers(fd_table: &FdTable, fd: u32, file: Handle<FileDescription>) -> bool {
        fence(Ordering::SeqCst);
        fd_table.file_at(fd) == Some(file)
    }

    /// `flock(2)` on `fd`: `LOCK_SH`, `LOCK_EX` or `LOCK_UN`, optionally `| LOCK_NB`.
    pub fn flock(
        &self,
        fd_table: &FdTable,
        fd: u32,
        op: u32,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        if op & LOCK_MAND != 0 {
            return Ok(());
        }
        let kind = match op & !LOCK_NB {
            LOCK_SH => Some(false),
            LOCK_EX => Some(true),
            LOCK_UN => None,
            _ => return Err(Errno::EINVAL),
        };
        let pinned: PinnedFile = fd_table.get_and_pin(thread, self.file_table(), fd)?;
        let file = pinned.handle();
        let res = self
            .lock_target(thread, file)
            .and_then(|(key, flags, backend)| {
                if flags.contains(OpenFlags::PATH) {
                    return Err(Errno::EBADF);
                }
                match backend {
                    Some((target, backend)) => {
                        if op & LOCK_NB != 0 || kind.is_none() {
                            self.locks()
                                .set_backend_flock(key, target, &backend, file, kind)
                        } else {
                            self.locks().set_backend_flock_wait(
                                key, target, &backend, file, kind, owner, thread,
                            )
                        }
                    }
                    None => {
                        if op & LOCK_NB != 0 || kind.is_none() {
                            self.locks().flock(key, file, kind)
                        } else {
                            self.locks().flock_wait(key, file, kind, owner, thread)
                        }
                    }
                }
            });
        self.unpin_file(thread, pinned);
        res
    }
}
