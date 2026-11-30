//! `chdir(2)` — change the working directory.

use rvisor_kernel_arch::arm64::syscall::SYS_CHDIR as SYS_CHDIR_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CHDIR as SYS_CHDIR_X86_64;

use crate::sys::_fs::{caller_cred, read_path, require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "chdir";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CHDIR_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CHDIR_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, _, fs_ctx) = tri!(require_fs(ctx));
    let path = tri!(read_path(ctx, args.args[0]));
    let cred = caller_cred(ctx);
    vfs.chdir_with_cred(ctx.thread, fs_ctx, &path, cred)
        .map(|()| 0)
        .into()
}
