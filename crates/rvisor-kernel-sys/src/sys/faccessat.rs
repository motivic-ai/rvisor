//! `faccessat(2)` — `faccessat2(dirfd, path, mode, 0)` (the syscall has no flags).

use rvisor_kernel_arch::arm64::syscall::SYS_FACCESSAT as SYS_FACCESSAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FACCESSAT as SYS_FACCESSAT_X86_64;

use crate::sys::faccessat2::faccessat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "faccessat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FACCESSAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FACCESSAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    faccessat_impl(ctx, args.args[0] as i32, args.args[1], args.args[2] as u32, 0)
}
