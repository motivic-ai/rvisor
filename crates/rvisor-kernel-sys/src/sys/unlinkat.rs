//! `unlinkat(2)` — remove a name, or an empty directory with `AT_REMOVEDIR`.

use rvisor_kernel_arch::arm64::syscall::SYS_UNLINKAT as SYS_UNLINKAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_UNLINKAT as SYS_UNLINKAT_X86_64;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::AT_REMOVEDIR;

use crate::sys::_fs::{caller_cred, read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "unlinkat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_UNLINKAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_UNLINKAT_X86_64 as usize);

/// Shared by `unlinkat(2)` and x86-64 `unlink(2)` / `rmdir(2)`.
pub(crate) fn unlinkat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    flags: u32,
) -> SyscallOutcome {
    if flags & !AT_REMOVEDIR != 0 {
        return Errno::EINVAL.into();
    }
    let path = tri!(read_path(ctx, path_ptr));
    let cred = caller_cred(ctx);
    with_at(ctx, dirfd, &path, |vfs, c| {
        if flags & AT_REMOVEDIR != 0 {
            vfs.rmdir_with_cred(ctx.thread, c, &path, cred)
        } else {
            vfs.unlink_with_cred(ctx.thread, c, &path, cred)
        }
    })
    .map(|()| 0)
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    unlinkat_impl(ctx, args.args[0] as i32, args.args[1], args.args[2] as u32)
}
