//! `accept(2)` — accept an incoming connection on a listening socket.

use rvisor_kernel_arch::arm64::syscall::SYS_ACCEPT as SYS_ACCEPT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_ACCEPT as SYS_ACCEPT_X86_64;

use crate::sys::_sock::accept_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "accept";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_ACCEPT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_ACCEPT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    accept_impl(ctx, args.args[0], args.args[1], args.args[2], 0)
}
