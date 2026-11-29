//! `access(2)` — x86-64 legacy `faccessat(AT_FDCWD, path, mode)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_ACCESS as SYS_ACCESS_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::faccessat2::faccessat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "access";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_ACCESS_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    faccessat_impl(ctx, AT_FDCWD, args.args[0], args.args[1] as u32, 0)
}
