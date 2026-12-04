//! `fchdir(2)` — change the working directory to an open directory descriptor.

use rvisor_kernel_arch::arm64::syscall::SYS_FCHDIR as SYS_FCHDIR_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FCHDIR as SYS_FCHDIR_X86_64;

use crate::sys::_fs::{pin_dirfd, require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fchdir";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FCHDIR_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FCHDIR_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, fs_ctx) = tri!(require_fs(ctx));
    let dir = tri!(pin_dirfd(vfs, ctx.thread, fd_table, args.args[0] as i32));
    vfs.fs_contexts()
        .set_cwd(ctx.thread, vfs.mounts(), fs_ctx, dir)
        .map(|()| 0)
        .into()
}
