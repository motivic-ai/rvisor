//! `fsync(2)` — flush a file's data and metadata to durable storage.

use rvisor_kernel_arch::arm64::syscall::SYS_FSYNC as SYS_FSYNC_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FSYNC as SYS_FSYNC_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fsync";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FSYNC_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FSYNC_X86_64 as usize);

/// Shared by `fsync(2)` (`datasync = false`) and `fdatasync(2)` (`datasync = true`).
///
/// Built-in regular/directory/extent/memfd files return `0` immediately; custom
/// `FileKind`s dispatch to `FileOps::fsync` outside all VFS locks and epoch pins;
/// non-syncable built-in kinds (pipes, sockets, eventfd, epoll, procfs, built-in
/// devices) return `EINVAL`, and `O_PATH` descriptors return `EBADF`.
pub(crate) fn fsync_impl(ctx: &mut SyscallCtx<'_>, fd_raw: u64, datasync: bool) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(fd_raw));
    tri!(vfs.fsync(ctx.thread, fd_table, fd as i32, datasync));
    SyscallOutcome::Return(0)
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fsync_impl(ctx, args.args[0], false)
}
