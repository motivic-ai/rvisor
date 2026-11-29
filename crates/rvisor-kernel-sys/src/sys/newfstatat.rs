//! `newfstatat(2)` (`fstatat`) — `struct stat` for a `*at` path.

use rvisor_kernel_arch::arm64::syscall::SYS_NEWFSTATAT as SYS_NEWFSTATAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_NEWFSTATAT as SYS_NEWFSTATAT_X86_64;
use rvisor_kernel_abi::errno::Errno;

use crate::sys::_fs::{AT_EMPTY_PATH, AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW, encode_stat, stat_at, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "newfstatat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_NEWFSTATAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_NEWFSTATAT_X86_64 as usize);

/// Shared by `newfstatat(2)` and x86-64 `stat(2)` / `lstat(2)`.
pub(crate) fn fstatat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    buf_ptr: u64,
    flags: u32,
) -> SyscallOutcome {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT) != 0 {
        return Errno::EINVAL.into();
    }
    let st = tri!(stat_at(ctx, dirfd, path_ptr, flags));
    tri!(ctx.copy_out(buf_ptr, &encode_stat(ctx.arch(), &st)));
    SyscallOutcome::Return(0)
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fstatat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2],
        args.args[3] as u32,
    )
}
