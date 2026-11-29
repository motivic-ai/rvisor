//! `execve(2)` — replace the calling process image with a static executable.

use rvisor_kernel_arch::arm64::syscall::SYS_EXECVE as SYS_EXECVE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_EXECVE as SYS_EXECVE_X86_64;

use crate::process::do_execve;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "execve";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EXECVE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EXECVE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    do_execve(ctx, args.args[0], args.args[1], args.args[2])
}
