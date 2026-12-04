//! `ftruncate(2)` — resize an open regular file (`EINVAL` unless open for writing).

use rvisor_kernel_arch::arm64::syscall::SYS_FTRUNCATE as SYS_FTRUNCATE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FTRUNCATE as SYS_FTRUNCATE_X86_64;

use crate::sys::_fs::{caller_cred, offset_from_arg, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "ftruncate";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FTRUNCATE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FTRUNCATE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let len = tri!(offset_from_arg(args.args[1]));
    let cred = caller_cred(ctx);
    vfs.ftruncate_with_cred(ctx.thread, fd_table, fd, len, cred)
        .map(|()| 0)
        .into()
}
