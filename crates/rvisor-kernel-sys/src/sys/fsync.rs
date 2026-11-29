//! `fsync(2)` — flush a file; data is already durable in-memory (`EINVAL` without fsync support).

use rvisor_kernel_arch::x86_64::syscall::SYS_FSYNC as SYS_FSYNC_X86_64;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{FileKind, OpenFlags};

use crate::sys::_fs::{ARM64_SYS_FSYNC, file_info, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fsync";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_FSYNC);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FSYNC_X86_64 as usize);

/// Shared by `fsync(2)` and `fdatasync(2)`: Linux returns `EINVAL` for files whose
/// `file_operations` lack `fsync` (pipes, sockets, eventfd, epoll, most devices, procfs).
pub(crate) fn fsync_impl(ctx: &mut SyscallCtx<'_>, fd_raw: u64) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(fd_raw));
    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    if info.flags.contains(OpenFlags::PATH) {
        return Errno::EBADF.into();
    }
    match info.kind {
        FileKind::REGULAR | FileKind::DIRECTORY | FileKind::EXTENT_FILE | FileKind::MEMFD => {
            SyscallOutcome::Return(0)
        }
        _ => Errno::EINVAL.into(),
    }
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fsync_impl(ctx, args.args[0])
}
