//! `chmod(2)` — x86-64 legacy `fchmodat(AT_FDCWD, ...)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_CHMOD as SYS_CHMOD_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::fchmodat::fchmodat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "chmod";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CHMOD_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fchmodat_impl(ctx, AT_FDCWD, args.args[0], args.args[1] as u32)
}
