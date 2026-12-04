//! `fchmodat(2)` — change permission bits of a `*at` path (follows symlinks).

use rvisor_kernel_arch::arm64::syscall::SYS_FCHMODAT as SYS_FCHMODAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FCHMODAT as SYS_FCHMODAT_X86_64;

use crate::sys::_fs::{read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fchmodat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FCHMODAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FCHMODAT_X86_64 as usize);

/// Shared by `fchmodat(2)` and x86-64 `chmod(2)`.
pub(crate) fn fchmodat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    mode: u32,
) -> SyscallOutcome {
    let path = tri!(read_path(ctx, path_ptr));
    with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.chmod(ctx.thread, c, &path, mode)
    })
    .map(|()| 0)
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fchmodat_impl(ctx, args.args[0] as i32, args.args[1], args.args[2] as u32)
}
