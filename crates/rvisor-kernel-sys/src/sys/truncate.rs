//! `truncate(2)` — resize the regular file at `path`.

use rvisor_kernel_arch::arm64::syscall::SYS_TRUNCATE as SYS_TRUNCATE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_TRUNCATE as SYS_TRUNCATE_X86_64;

use crate::sys::_fs::{caller_cred, offset_from_arg, read_path, require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "truncate";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_TRUNCATE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_TRUNCATE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, _, fs_ctx) = tri!(require_fs(ctx));
    let len = tri!(offset_from_arg(args.args[1]));
    let path = tri!(read_path(ctx, args.args[0]));
    let cred = caller_cred(ctx);
    vfs.truncate_with_cred(ctx.thread, fs_ctx, &path, len, cred)
        .map(|()| 0)
        .into()
}
