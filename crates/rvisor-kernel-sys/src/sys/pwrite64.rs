//! `pwrite64(2)` — write at an explicit offset (`O_APPEND` files append, as on Linux).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_PWRITE64 as SYS_PWRITE64_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PWRITE64 as SYS_PWRITE64_X86_64;
use rvisor_kernel_fs::{FileKind, OpenFlags};

use crate::sys::_fs::{clamp_write_rlimit_fsize, file_info, offset_from_arg, tri};
use crate::sys::_sock::{MAX_RW_COUNT, MAX_SOCK_IO, fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pwrite64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PWRITE64_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PWRITE64_X86_64 as usize);

/// Validate a positional write in Linux's order: seekable (`ESPIPE`), writable (`EBADF`),
/// and in `loff_t` range.
pub(crate) fn check_pwrite(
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
    if !info.flags.is_writable() {
        return Err(Errno::EBADF);
    }
    match offset.checked_add(len) {
        Some(end) if end <= i64::MAX as u64 => Ok(()),
        _ => Err(Errno::EINVAL),
    }
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let offset = tri!(offset_from_arg(args.args[3]));
    let len = usize::try_from(args.args[2])
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT)
        .min(MAX_SOCK_IO);
    tri!(check_pwrite(ctx, fd, offset, args.args[2]));
    let len = tri!(clamp_write_rlimit_fsize(
        ctx,
        vfs,
        fd_table,
        fd,
        Some(offset),
        len
    ));
    let mut data = vec![0u8; len];
    let copied = if len == 0 {
        0
    } else {
        tri!(ctx.copy_in_partial(args.args[1], &mut data))
    };
    vfs.pwrite(ctx.thread, fd_table, fd, offset, &data[..copied])
        .map(|n| n as u64)
        .into()
}
