//! `readlinkat(2)` — copy a symlink target (no NUL, truncated to `bufsiz`).

use rvisor_kernel_arch::arm64::syscall::SYS_READLINKAT as SYS_READLINKAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_READLINKAT as SYS_READLINKAT_X86_64;
use rvisor_kernel_abi::errno::Errno;

use crate::sys::_fs::{read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "readlinkat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_READLINKAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_READLINKAT_X86_64 as usize);

/// Shared by `readlinkat(2)` and x86-64 `readlink(2)`.
pub(crate) fn readlinkat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    buf_ptr: u64,
    bufsiz: u64,
) -> SyscallOutcome {
    let bufsiz = bufsiz as i32;
    if bufsiz <= 0 {
        return Errno::EINVAL.into();
    }
    let path = tri!(read_path(ctx, path_ptr));
    let target = tri!(with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.readlink(ctx.thread, c, &path)
    }));
    let n = target.len().min(bufsiz as usize);
    tri!(ctx.copy_out(buf_ptr, &target[..n]));
    SyscallOutcome::Return(n as u64)
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    readlinkat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2],
        args.args[3],
    )
}
