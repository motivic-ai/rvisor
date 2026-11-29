//! `symlink(2)` — x86-64 legacy `symlinkat(target, AT_FDCWD, linkpath)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_SYMLINK as SYS_SYMLINK_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::symlinkat::symlinkat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "symlink";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SYMLINK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    symlinkat_impl(ctx, args.args[0], AT_FDCWD, args.args[1])
}
