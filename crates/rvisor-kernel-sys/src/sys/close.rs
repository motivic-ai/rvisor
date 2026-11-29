//! `close(2)` — close an open file descriptor via `rvisor-kernel-fs`.

use rvisor_kernel_arch::arm64::syscall::SYS_CLOSE as SYS_CLOSE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CLOSE as SYS_CLOSE_X86_64;

use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "close";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLOSE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CLOSE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };

    match vfs.close(ctx.thread, fd_table, fd) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
