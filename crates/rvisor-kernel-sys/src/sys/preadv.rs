//! `preadv(2)` — positional scatter read (`pos_h` is ignored on 64-bit, as on Linux).

use rvisor_kernel_arch::arm64::syscall::SYS_PREADV as SYS_PREADV_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PREADV as SYS_PREADV_X86_64;

use crate::sys::_fs::{iov_total, offset_from_arg, read_iovecs, scatter_iovecs, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::sys::pread64::check_pread;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "preadv";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PREADV_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PREADV_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let iovs = tri!(read_iovecs(ctx, args.args[1], args.args[2]));
    let offset = tri!(offset_from_arg(args.args[3]));
    let total = iov_total(&iovs);
    tri!(check_pread(ctx, fd, offset, total as u64));
    let mut buf = vec![0u8; total];
    let n = tri!(vfs.pread(ctx.thread, fd_table, fd, offset, &mut buf));
    scatter_iovecs(ctx, &iovs, &buf[..n])
        .map(|n| n as u64)
        .into()
}
