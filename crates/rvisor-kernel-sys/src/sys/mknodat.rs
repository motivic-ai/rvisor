//! `mknodat(2)` — create a regular file, FIFO, socket or device node.

use rvisor_kernel_arch::arm64::syscall::SYS_MKNODAT as SYS_MKNODAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MKNODAT as SYS_MKNODAT_X86_64;

use crate::sys::_fs::{caller_cred, read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mknodat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MKNODAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MKNODAT_X86_64 as usize);

/// Shared by `mknodat(2)` and x86-64 `mknod(2)`. `dev` is the kernel's 32-bit `dev_t`,
/// whose encoding matches `makedev` for every 32-bit device number.
pub(crate) fn mknodat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    mode: u32,
    dev: u32,
) -> SyscallOutcome {
    let path = tri!(read_path(ctx, path_ptr));
    let cred = caller_cred(ctx);
    with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.mknod_with_cred(ctx.thread, c, &path, mode, u64::from(dev), cred)
    })
    .map(|()| 0)
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    mknodat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2] as u32,
        args.args[3] as u32,
    )
}
