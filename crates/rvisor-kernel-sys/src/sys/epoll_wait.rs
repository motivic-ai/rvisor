//! `epoll_wait(2)` — x86-64 `epoll_wait` delegating to `epoll_pwait` without a signal mask.

use rvisor_kernel_arch::x86_64::syscall::SYS_EPOLL_WAIT as SYS_EPOLL_WAIT_X86_64;

use crate::sys::_sock::epoll_wait_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "epoll_wait";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EPOLL_WAIT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    epoll_wait_impl(
        ctx,
        args.args[0],
        args.args[1],
        args.args[2] as i32,
        args.args[3] as i32,
        0,
        8,
    )
}
