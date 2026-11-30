//! Standard Linux `/dev` device filesystem (`devfs`) with character devices
//! (`/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random`, `/dev/urandom`,
//! `/dev/ptmx`, `/dev/tty`), `/dev/stdin|stdout|stderr` symlinks, and the
//! `/dev/pts` mountpoint directory.
//!
//! Strictly Rule H1 compliant: `/dev/urandom` and `/dev/random` obtain random
//! bytes exclusively through [`rvisor_kernel_core::host().fill_random`].

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

use crate::abi::{PollEvents, SeekFrom, Stat, makedev};
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps, ReadinessListener};

/// Character device backend tag: `/dev/null` (`1:3`).
pub const CHAR_DEV_NULL: u64 = 1;
/// Character device backend tag: `/dev/zero` (`1:5`).
pub const CHAR_DEV_ZERO: u64 = 2;
/// Character device backend tag: `/dev/full` (`1:7`).
pub const CHAR_DEV_FULL: u64 = 3;
/// Character device backend tag: `/dev/random` (`1:8`).
pub const CHAR_DEV_RANDOM: u64 = 4;
/// Character device backend tag: `/dev/urandom` (`1:9`).
pub const CHAR_DEV_URANDOM: u64 = 5;
/// Character device backend tag: `/dev/ptmx` (`5:2`).
pub const CHAR_DEV_PTMX: u64 = 6;
/// Character device backend tag: `/dev/tty` (`5:0`).
pub const CHAR_DEV_TTY: u64 = 7;

/// Built-in [`FileOps`] handler for [`FileKind::CHAR_DEV`] (`/dev/null`, `/dev/zero`,
/// `/dev/full`, `/dev/random`, `/dev/urandom`).
///
/// Note: `/dev/ptmx` and `/dev/tty` are dispatched at `open()` time in [`crate::Vfs`]
/// directly into [`FileKind::PTY_MASTER`] and [`FileKind::PTY_SLAVE`].
/// `(name, major, minor, CHAR_DEV_* tag)` of every character device the sandbox implements.
const DEVICES: &[(&[u8], u32, u32, u64)] = &[
    (b"null", 1, 3, CHAR_DEV_NULL),
    (b"zero", 1, 5, CHAR_DEV_ZERO),
    (b"full", 1, 7, CHAR_DEV_FULL),
    (b"random", 1, 8, CHAR_DEV_RANDOM),
    (b"urandom", 1, 9, CHAR_DEV_URANDOM),
    (b"ptmx", 5, 2, CHAR_DEV_PTMX),
    (b"tty", 5, 0, CHAR_DEV_TTY),
];

/// The `CHAR_DEV_*` tag implementing device number `rdev`, or `0` if none does (a
/// `mknod`ed or image device node opens as the device its number names).
pub fn char_dev_for_rdev(rdev: u64) -> u64 {
    DEVICES
        .iter()
        .find(|&&(_, maj, min, _)| makedev(maj, min) == rdev)
        .map_or(0, |d| d.3)
}

pub struct CharDevFileOps;

impl FileOps for CharDevFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        match ctx.backend_id {
            CHAR_DEV_NULL => Ok(0),
            CHAR_DEV_ZERO | CHAR_DEV_FULL => {
                buf.fill(0);
                Ok(buf.len())
            }
            CHAR_DEV_RANDOM | CHAR_DEV_URANDOM => {
                host().fill_random(buf).map_err(host_to_errno)?;
                Ok(buf.len())
            }
            _ => Err(Errno::ENXIO),
        }
    }

    fn pread(&self, ctx: &FileOpContext<'_>, _offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        self.read(ctx, buf)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        match ctx.backend_id {
            CHAR_DEV_NULL | CHAR_DEV_ZERO | CHAR_DEV_RANDOM | CHAR_DEV_URANDOM => Ok(data.len()),
            CHAR_DEV_FULL => Err(Errno::ENOSPC),
            _ => Err(Errno::ENXIO),
        }
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, _offset: u64, data: &[u8]) -> Result<usize, Errno> {
        self.write(ctx, data)
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, _whence: SeekFrom) -> Result<u64, Errno> {
        match ctx.backend_id {
            CHAR_DEV_NULL | CHAR_DEV_ZERO | CHAR_DEV_FULL | CHAR_DEV_RANDOM | CHAR_DEV_URANDOM => {
                Ok(0)
            }
            _ => Err(Errno::ESPIPE),
        }
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM
    }

    fn supports_epoll(&self, ctx: &FileOpContext<'_>) -> bool {
        matches!(ctx.backend_id, CHAR_DEV_RANDOM | CHAR_DEV_URANDOM)
    }

    fn register_waiter(
        &self,
        ctx: &FileOpContext<'_>,
        _listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        if matches!(ctx.backend_id, CHAR_DEV_RANDOM | CHAR_DEV_URANDOM) {
            Ok(0)
        } else {
            Err(Errno::EOPNOTSUPP)
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }
}

/// Mountable `/dev` filesystem populated with standard Linux character devices,
/// standard-stream symlinks (`/proc/self/fd/{0,1,2}`), `/dev/fd`, and a `/pts` mountpoint directory.
pub struct DevFs {
    fs: Arc<Filesystem>,
}

impl DevFs {
    /// Construct a new [`DevFs`] populated with all standard Linux device nodes.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
    ) -> Result<Self, Errno> {
        let config = FilesystemConfig::compact("devfs");
        let fs = Filesystem::new(quiescence, thread, config, None).map_err(host_to_errno)?;
        let root = fs.root_dentry();

        for &(name, maj, min, tag) in DEVICES {
            let spec = CreateInodeSpec::char_dev(0o666, makedev(maj, min), FileKind::CHAR_DEV, tag);
            let _ = fs.create_entry(thread, root, name, &spec, false)?;
        }

        let symlinks: &[(&[u8], &[u8])] = &[
            (b"stdin", b"/proc/self/fd/0"),
            (b"stdout", b"/proc/self/fd/1"),
            (b"stderr", b"/proc/self/fd/2"),
            (b"fd", b"/proc/self/fd"),
        ];
        for &(name, target) in symlinks {
            let spec = CreateInodeSpec::symlink(target.to_vec());
            let _ = fs.create_entry(thread, root, name, &spec, false)?;
        }

        // `/dev/pts` mountpoint directory for `DevPtsFs`.
        let pts_spec = CreateInodeSpec::directory(0o755);
        let _ = fs.create_entry(thread, root, b"pts", &pts_spec, false)?;

        Ok(Self { fs })
    }

    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }
}
