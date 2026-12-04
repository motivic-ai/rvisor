//! `fdatasync(2)` — flush a file's data to durable storage (`datasync = true`).

use rvisor_kernel_arch::arm64::syscall::SYS_FDATASYNC as SYS_FDATASYNC_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FDATASYNC as SYS_FDATASYNC_X86_64;

use crate::sys::fsync::fsync_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fdatasync";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FDATASYNC_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FDATASYNC_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fsync_impl(ctx, args.args[0], true)
}
