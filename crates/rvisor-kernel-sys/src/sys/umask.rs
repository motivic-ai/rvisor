//! `umask(2)` — set the file creation mask (`& 0777`) and return the previous one.

use rvisor_kernel_arch::arm64::syscall::SYS_UMASK as SYS_UMASK_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_UMASK as SYS_UMASK_X86_64;

use crate::sys::_fs::{require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "umask";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_UMASK_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_UMASK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, _, fs_ctx) = tri!(require_fs(ctx));
    vfs.fs_contexts()
        .set_umask(fs_ctx, args.args[0] as u32 & 0o777)
        .map(u64::from)
        .into()
}
