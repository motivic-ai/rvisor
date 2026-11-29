//! `rmdir(2)` — x86-64 legacy `unlinkat(AT_FDCWD, path, AT_REMOVEDIR)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_RMDIR as SYS_RMDIR_X86_64;
use rvisor_kernel_abi::fcntl::{AT_FDCWD, AT_REMOVEDIR};

use crate::sys::unlinkat::unlinkat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rmdir";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RMDIR_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    unlinkat_impl(ctx, AT_FDCWD, args.args[0], AT_REMOVEDIR)
}
