//! `symlinkat(2)` — create a symbolic link `linkpath -> target`.

use rvisor_kernel_arch::arm64::syscall::SYS_SYMLINKAT as SYS_SYMLINKAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SYMLINKAT as SYS_SYMLINKAT_X86_64;

use crate::sys::_fs::{caller_cred, read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "symlinkat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SYMLINKAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SYMLINKAT_X86_64 as usize);

/// Shared by `symlinkat(2)` and x86-64 `symlink(2)`.
pub(crate) fn symlinkat_impl(
    ctx: &mut SyscallCtx<'_>,
    target_ptr: u64,
    dirfd: i32,
    link_ptr: u64,
) -> SyscallOutcome {
    let target = tri!(read_path(ctx, target_ptr));
    let link = tri!(read_path(ctx, link_ptr));
    let cred = caller_cred(ctx);
    with_at(ctx, dirfd, &link, |vfs, c| {
        vfs.symlink_with_cred(ctx.thread, c, &target, &link, cred)
    })
    .map(|()| 0)
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    symlinkat_impl(ctx, args.args[0], args.args[1] as i32, args.args[2])
}
