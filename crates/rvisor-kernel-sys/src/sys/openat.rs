//! `openat(2)` — open a pathname relative to `dirfd` (`AT_FDCWD` or directory FD),
//! including `/proc/net/*` and `/proc/sys/net/*` attribute files.

use rvisor_kernel_arch::arm64::syscall::SYS_OPENAT as SYS_OPENAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_OPENAT as SYS_OPENAT_X86_64;

use crate::sys::_sock::openat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "openat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_OPENAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_OPENAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    openat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2] as u32,
        args.args[3] as u32,
    )
}
