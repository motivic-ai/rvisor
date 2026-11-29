//! `stat(2)` — x86-64 legacy `newfstatat(AT_FDCWD, ...)` that follows symlinks.

use rvisor_kernel_arch::x86_64::syscall::SYS_STAT as SYS_STAT_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::newfstatat::fstatat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "stat";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_STAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fstatat_impl(ctx, AT_FDCWD, args.args[0], args.args[1], 0)
}
