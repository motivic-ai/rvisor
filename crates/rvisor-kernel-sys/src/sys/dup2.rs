//! `dup2(2)` — x86-64 duplicate onto `newfd` (`dup2(fd, fd)` returns `fd` if open).

use rvisor_kernel_arch::x86_64::syscall::SYS_DUP2 as SYS_DUP2_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "dup2";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_DUP2_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let old_fd = tri!(fd_from_arg(args.args[0]));
    let new_fd = tri!(fd_from_arg(args.args[1]));
    vfs.dup2(ctx.thread, fd_table, old_fd, new_fd)
        .map(u64::from)
        .into()
}
