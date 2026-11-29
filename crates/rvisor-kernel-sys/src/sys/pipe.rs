//! `pipe(2)` — x86-64 legacy `pipe2(fds, 0)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_PIPE as SYS_PIPE_X86_64;

use crate::sys::pipe2::pipe_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pipe";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PIPE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    pipe_impl(ctx, args.args[0], 0)
}
