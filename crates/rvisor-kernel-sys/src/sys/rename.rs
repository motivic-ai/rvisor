//! `rename(2)` — x86-64 legacy `renameat2(AT_FDCWD, old, AT_FDCWD, new, 0)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_RENAME as SYS_RENAME_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::renameat2::renameat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rename";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RENAME_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    renameat_impl(ctx, AT_FDCWD, args.args[0], AT_FDCWD, args.args[1], 0)
}
