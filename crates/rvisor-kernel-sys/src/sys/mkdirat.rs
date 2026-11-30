//! `mkdirat(2)` — create a directory (`mode & 01777 & ~umask`).

use rvisor_kernel_arch::arm64::syscall::SYS_MKDIRAT as SYS_MKDIRAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MKDIRAT as SYS_MKDIRAT_X86_64;

use crate::sys::_fs::{caller_cred, read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mkdirat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MKDIRAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MKDIRAT_X86_64 as usize);

/// Shared by `mkdirat(2)` and x86-64 `mkdir(2)`.
pub(crate) fn mkdirat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    mode: u32,
) -> SyscallOutcome {
    let path = tri!(read_path(ctx, path_ptr));
    let cred = caller_cred(ctx);
    with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.mkdir_with_cred(ctx.thread, c, &path, mode & 0o1777, cred)
    })
    .map(|()| 0)
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    mkdirat_impl(ctx, args.args[0] as i32, args.args[1], args.args[2] as u32)
}
