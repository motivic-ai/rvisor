//! `dup3(2)` — duplicate onto `newfd` with `O_CLOEXEC` (`EINVAL` if `oldfd == newfd`).

use rvisor_kernel_arch::arm64::syscall::SYS_DUP3 as SYS_DUP3_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_DUP3 as SYS_DUP3_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "dup3";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_DUP3_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_DUP3_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let old_fd = tri!(fd_from_arg(args.args[0]));
    let new_fd = tri!(fd_from_arg(args.args[1]));
    vfs.dup3(ctx.thread, fd_table, old_fd, new_fd, args.args[2] as u32)
        .map(u64::from)
        .into()
}
