//! `pread64(2)` — read at an explicit offset without moving the file offset.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_PREAD64 as SYS_PREAD64_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PREAD64 as SYS_PREAD64_X86_64;
use rvisor_kernel_fs::{FileKind, OpenFlags};

use crate::sys::_fs::{file_info, offset_from_arg, tri};
use crate::sys::_sock::{MAX_RW_COUNT, MAX_SOCK_IO, fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pread64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PREAD64_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PREAD64_X86_64 as usize);

/// Validate a positional read in Linux's order: seekable (`ESPIPE`), readable (`EBADF`),
/// not a directory (`EISDIR`), and `offset + len` within `loff_t` (`EINVAL`).
pub(crate) fn check_pread(
    ctx: &SyscallCtx<'_>,
    fd: u32,
    offset: u64,
    len: u64,
) -> Result<(), Errno> {
    let (vfs, fd_table) = require_vfs(ctx)?;
    let info = file_info(vfs, ctx.thread, fd_table, fd)?;
    if info.flags.contains(OpenFlags::PATH) {
        return Err(Errno::EBADF);
    }
    match info.kind {
        FileKind::PIPE
        | FileKind::UNIX_SOCKET
        | FileKind::INET_SOCKET
        | FileKind::NETLINK_SOCKET
        | FileKind::EVENTFD
        | FileKind::SIGNALFD
        | FileKind::EPOLL => return Err(Errno::ESPIPE),
        _ => {}
    }
    if !info.flags.is_readable() {
        return Err(Errno::EBADF);
    }
    if info.kind == FileKind::DIRECTORY {
        return Err(Errno::EISDIR);
    }
    match offset.checked_add(len) {
        Some(end) if end <= i64::MAX as u64 => Ok(()),
        _ => Err(Errno::EINVAL),
    }
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let buf_ptr = args.args[1];
    let offset = tri!(offset_from_arg(args.args[3]));
    let len = usize::try_from(args.args[2])
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT)
        .min(MAX_SOCK_IO);
    tri!(check_pread(ctx, fd, offset, args.args[2]));
    let mut buf = vec![0u8; len];
    let n = tri!(vfs.pread(ctx.thread, fd_table, fd, offset, &mut buf));
    tri!(ctx.copy_out(buf_ptr, &buf[..n]));
    SyscallOutcome::Return(n as u64)
}
