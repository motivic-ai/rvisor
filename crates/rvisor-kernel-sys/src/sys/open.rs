//! `open(2)` — x86-64 legacy open syscall delegating to `openat(AT_FDCWD, ...)`.

use rvisor_kernel_abi::fcntl::AT_FDCWD;
use rvisor_kernel_arch::x86_64::syscall::SYS_OPEN as SYS_OPEN_X86_64;

use crate::sys::_sock::openat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "open";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_OPEN_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    openat_impl(
        ctx,
        AT_FDCWD,
        args.args[0],
        args.args[1] as u32,
        args.args[2] as u32,
    )
}
