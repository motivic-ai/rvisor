//! [`FileOps`] adapters for [`crate::ops::FileKind::PTY_MASTER`] and
//! [`crate::ops::FileKind::PTY_SLAVE`].

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::WaitQueue;
use rvisor_kernel_table::Handle;

use crate::abi::{OpenFlags, PollEvents, S_ALLPERMS, S_IFCHR, Stat, makedev};
use crate::ops::{FileOpContext, FileOps};

use super::registry::PtyRegistry;
use super::termios::UNIX98_PTY_SLAVE_MAJOR;

/// [`FileOps`] adapter for [`crate::ops::FileKind::PTY_MASTER`].
pub struct PtyMasterFileOps {
    registry: Arc<PtyRegistry>,
}

impl PtyMasterFileOps {
    pub fn new(registry: Arc<PtyRegistry>) -> Arc<Self> {
        Arc::new(Self { registry })
    }
}

impl FileOps for PtyMasterFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pty.try_read_master(buf, ctx.thread, &self.registry.tasks, &self.registry.epoll)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        let sink = self.registry.current_sink();
        pty.try_write_master(
            data,
            ctx.thread,
            &self.registry.tasks,
            &self.registry.epoll,
            sink.as_ref(),
        )
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => pty.poll_master(),
            None => PollEvents::NVAL,
        }
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        self.registry
            .ioctl_scalar(ctx.backend_id, true, cmd, arg, ctx.thread)
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.registry.release_master(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: makedev(5, 2),
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => vec![pty.master_wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}

/// [`FileOps`] adapter for [`crate::ops::FileKind::PTY_SLAVE`].
pub struct PtySlaveFileOps {
    registry: Arc<PtyRegistry>,
}

impl PtySlaveFileOps {
    pub fn new(registry: Arc<PtyRegistry>) -> Arc<Self> {
        Arc::new(Self { registry })
    }
}

impl FileOps for PtySlaveFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pty.try_read_slave(
            buf,
            ctx.flags.contains(OpenFlags::NONBLOCK),
            ctx.thread,
            &self.registry.tasks,
            &self.registry.epoll,
        )
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pty.try_write_slave(data, ctx.thread, &self.registry.tasks, &self.registry.epoll)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => pty.poll_slave(),
            None => PollEvents::NVAL,
        }
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        self.registry
            .ioctl_scalar(ctx.backend_id, false, cmd, arg, ctx.thread)
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.registry.release_slave(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let pty = self.registry.get(ctx.backend_id);
        let index = pty.as_ref().map_or(ctx.backend_aux as u32, |p| p.index);
        if let Some(fs) = ctx.fs
            && ctx.inode.is_valid()
            && let Ok(st) = fs.stat_inode(ctx.inode)
        {
            return Ok(st);
        }
        let (mode_perms, uid, gid) = match pty {
            Some(ref p) => {
                let _g = p.lock.read();
                let inner = p.inner.lock().unwrap();
                (inner.pts_mode & S_ALLPERMS, inner.pts_uid, inner.pts_gid)
            }
            None => (0o620, 0, 0),
        };
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: S_IFCHR | mode_perms,
            nlink: 1,
            uid,
            gid,
            rdev: makedev(UNIX98_PTY_SLAVE_MAJOR, index),
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => vec![pty.slave_wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}
