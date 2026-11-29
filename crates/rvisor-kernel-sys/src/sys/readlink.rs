//! `readlink(2)` — x86-64 legacy `readlinkat(AT_FDCWD, ...)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_READLINK as SYS_READLINK_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::readlinkat::readlinkat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "readlink";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_READLINK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    readlinkat_impl(ctx, AT_FDCWD, args.args[0], args.args[1], args.args[2])
}
