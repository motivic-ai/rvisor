//! `linkat(2)` — create a hard link (`AT_SYMLINK_FOLLOW` resolves a trailing symlink).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::AT_SYMLINK_FOLLOW;
use rvisor_kernel_arch::arm64::syscall::SYS_LINKAT as SYS_LINKAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_LINKAT as SYS_LINKAT_X86_64;
use rvisor_kernel_fs::PinnedPath;

use crate::sys::_fs::{AT_EMPTY_PATH, at_start, read_path, require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "linkat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_LINKAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_LINKAT_X86_64 as usize);

/// Shared by `linkat(2)` and x86-64 `link(2)`.
pub(crate) fn linkat_impl(
    ctx: &mut SyscallCtx<'_>,
    old_dirfd: i32,
    old_ptr: u64,
    new_dirfd: i32,
    new_ptr: u64,
    flags: u32,
) -> SyscallOutcome {
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
        return Errno::EINVAL.into();
    }
    let (vfs, _, fs_ctx) = tri!(require_fs(ctx));
    let old = tri!(read_path(ctx, old_ptr));
    let new = tri!(read_path(ctx, new_ptr));
    let old_dir = tri!(at_start(ctx, old_dirfd, &old));
    let new_dir = match at_start(ctx, new_dirfd, &new) {
        Ok(d) => d,
        Err(err) => {
            if let Some(d) = old_dir {
                vfs.unpin_path(ctx.thread, d);
            }
            return err.into();
        }
    };
    let res = vfs.link_at(
        ctx.thread,
        fs_ctx,
        old_dir.as_ref().map(PinnedPath::as_handle),
        &old,
        new_dir.as_ref().map(PinnedPath::as_handle),
        &new,
        flags & AT_SYMLINK_FOLLOW != 0,
    );
    for d in [old_dir, new_dir].into_iter().flatten() {
        vfs.unpin_path(ctx.thread, d);
    }
    res.map(|()| 0).into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    linkat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2] as i32,
        args.args[3],
        args.args[4] as u32,
    )
}
