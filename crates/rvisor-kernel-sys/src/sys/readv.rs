//! `readv(2)` — scatter one read into guest `iovec` buffers.

use rvisor_kernel_arch::arm64::syscall::SYS_READV as SYS_READV_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_READV as SYS_READV_X86_64;

use crate::sys::_fs::{iov_total, read_iovecs, scatter_iovecs, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs, vfs_read_blocking};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "readv";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_READV_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_READV_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let iovs = tri!(read_iovecs(ctx, args.args[1], args.args[2]));
    let total = iov_total(&iovs);
    if total == 0 {
        return vfs
            .read(ctx.thread, fd_table, fd, &mut [])
            .map(|n| n as u64)
            .into();
    }
    let mut buf = vec![0u8; total];
    let n = match vfs_read_blocking(ctx, vfs, fd_table, fd, &mut buf) {
        Ok(n) => n,
        Err(outcome) => return outcome,
    };
    scatter_iovecs(ctx, &iovs, &buf[..n])
        .map(|n| n as u64)
        .into()
}
