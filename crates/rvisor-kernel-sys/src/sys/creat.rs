//! `creat(2)` — x86-64 legacy `open(path, O_CREAT | O_WRONLY | O_TRUNC, mode)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_CREAT as SYS_CREAT_X86_64;
use rvisor_kernel_abi::fcntl::{AT_FDCWD, O_CREAT, O_TRUNC, O_WRONLY};

use crate::sys::_sock::openat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "creat";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CREAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    openat_impl(
        ctx,
        AT_FDCWD,
        args.args[0],
        O_CREAT | O_WRONLY | O_TRUNC,
        args.args[1] as u32,
    )
}
