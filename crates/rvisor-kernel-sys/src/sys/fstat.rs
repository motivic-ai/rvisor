//! `fstat(2)` — architecture-exact `struct stat` for an open descriptor.

use rvisor_kernel_arch::arm64::syscall::SYS_FSTAT as SYS_FSTAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FSTAT as SYS_FSTAT_X86_64;

use crate::sys::_fs::{encode_stat, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fstat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FSTAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FSTAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let st = tri!(vfs.fstat(ctx.thread, fd_table, fd));
    tri!(ctx.copy_out(args.args[1], &encode_stat(ctx.arch(), &st)));
    SyscallOutcome::Return(0)
}
