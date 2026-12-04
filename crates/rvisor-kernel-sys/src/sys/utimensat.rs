//! `utimensat(2)` — set `atime`/`mtime` (`UTIME_NOW`, `UTIME_OMIT`, `NULL` path = `dirfd`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::AT_FDCWD;
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::syscall::SYS_UTIMENSAT as SYS_UTIMENSAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_UTIMENSAT as SYS_UTIMENSAT_X86_64;
use rvisor_kernel_fs::UtimeSpec;

use crate::sys::_fs::{
    AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, read_path_raw, require_fs, tri, with_at,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "utimensat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_UTIMENSAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_UTIMENSAT_X86_64 as usize);

const UTIME_NOW: i64 = (1 << 30) - 1;
const UTIME_OMIT: i64 = (1 << 30) - 2;

fn utime_spec(ts: Timespec) -> Result<UtimeSpec, Errno> {
    match ts.tv_nsec {
        UTIME_NOW => Ok(UtimeSpec::Now),
        UTIME_OMIT => Ok(UtimeSpec::Omit),
        nsec if (0..1_000_000_000).contains(&nsec) && ts.tv_sec >= 0 => (ts.tv_sec as u64)
            .checked_mul(1_000_000_000)
            .and_then(|s| s.checked_add(nsec as u64))
            .map(UtimeSpec::Set)
            .ok_or(Errno::EINVAL),
        _ => Err(Errno::EINVAL),
    }
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let dirfd = args.args[0] as i32;
    let path_ptr = args.args[1];
    let times_ptr = args.args[2];
    let flags = args.args[3] as u32;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Errno::EINVAL.into();
    }
    let (vfs, fd_table, _) = tri!(require_fs(ctx));
    let (atime, mtime) = if times_ptr == 0 {
        (UtimeSpec::Now, UtimeSpec::Now)
    } else {
        let a = tri!(ctx.read_timespec(times_ptr));
        let m = tri!(ctx.read_timespec(times_ptr.wrapping_add(16)));
        (tri!(utime_spec(a)), tri!(utime_spec(m)))
    };

    let on_fd = |fd: i32| -> SyscallOutcome {
        if fd == AT_FDCWD {
            return Errno::EFAULT.into();
        }
        let fd = tri!(u32::try_from(fd).map_err(|_| Errno::EBADF));
        vfs.futimens(ctx.thread, fd_table, fd, atime, mtime)
            .map(|()| 0)
            .into()
    };
    if path_ptr == 0 {
        if dirfd != AT_FDCWD && flags != 0 {
            return Errno::EINVAL.into();
        }
        return on_fd(dirfd);
    }
    let mut path = tri!(read_path_raw(ctx, path_ptr));
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Errno::ENOENT.into();
        }
        if dirfd != AT_FDCWD {
            return on_fd(dirfd);
        }
        path = b".".to_vec();
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.utimens(ctx.thread, c, &path, atime, mtime, follow)
    })
    .map(|()| 0)
    .into()
}
