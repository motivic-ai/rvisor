//! `signalfd(2)` — legacy x86-64 `signalfd4(fd, mask, sizemask, 0)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_SIGNALFD as SYS_SIGNALFD_X86_64;

use crate::sys::signalfd4::signalfd4_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "signalfd";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SIGNALFD_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    signalfd4_impl(ctx, args.args[0] as i32, args.args[1], args.args[2], 0)
}
