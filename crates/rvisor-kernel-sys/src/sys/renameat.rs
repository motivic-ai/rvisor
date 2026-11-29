//! `renameat(2)` — `renameat2(..., 0)`.

use rvisor_kernel_arch::arm64::syscall::SYS_RENAMEAT as SYS_RENAMEAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RENAMEAT as SYS_RENAMEAT_X86_64;

use crate::sys::renameat2::renameat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "renameat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RENAMEAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RENAMEAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    renameat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2] as i32,
        args.args[3],
        0,
    )
}
