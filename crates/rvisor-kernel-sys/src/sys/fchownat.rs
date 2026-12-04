//! `fchownat(2)` — change owner/group of a `*at` path (`-1` leaves an id unchanged).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::AT_FDCWD;
use rvisor_kernel_arch::arm64::syscall::SYS_FCHOWNAT as SYS_FCHOWNAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FCHOWNAT as SYS_FCHOWNAT_X86_64;

use crate::sys::_fs::{
    AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, read_path_raw, require_fs, tri, with_at,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fchownat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FCHOWNAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FCHOWNAT_X86_64 as usize);

#[inline]
pub(crate) fn id_arg(raw: u64) -> Option<u32> {
    let id = raw as u32;
    (id != u32::MAX).then_some(id)
}

/// Shared by `fchownat(2)` and x86-64 `chown(2)` / `lchown(2)`.
pub(crate) fn fchownat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    uid: u64,
    gid: u64,
    flags: u32,
) -> SyscallOutcome {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Errno::EINVAL.into();
    }
    let (vfs, fd_table, _) = tri!(require_fs(ctx));
    let (uid, gid) = (id_arg(uid), id_arg(gid));
    let mut path = tri!(read_path_raw(ctx, path_ptr));
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Errno::ENOENT.into();
        }
        if dirfd != AT_FDCWD {
            let fd = tri!(u32::try_from(dirfd).map_err(|_| Errno::EBADF));
            return vfs
                .fchown(ctx.thread, fd_table, fd, uid, gid)
                .map(|()| 0)
                .into();
        }
        path = b".".to_vec();
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.chown(ctx.thread, c, &path, uid, gid, follow)
    })
    .map(|()| 0)
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fchownat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2],
        args.args[3],
        args.args[4] as u32,
    )
}
