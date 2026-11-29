//! `unlink(2)` — x86-64 legacy `unlinkat(AT_FDCWD, path, 0)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_UNLINK as SYS_UNLINK_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::unlinkat::unlinkat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "unlink";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_UNLINK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    unlinkat_impl(ctx, AT_FDCWD, args.args[0], 0)
}
