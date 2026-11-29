//! `pwritev(2)` — positional gather write (`pos_h` is ignored on 64-bit, as on Linux).

use rvisor_kernel_arch::x86_64::syscall::SYS_PWRITEV as SYS_PWRITEV_X86_64;

use crate::sys::_fs::{ARM64_SYS_PWRITEV, gather_iovecs, iov_total, offset_from_arg, read_iovecs, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::sys::pwrite64::check_pwrite;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pwritev";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_PWRITEV);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PWRITEV_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let iovs = tri!(read_iovecs(ctx, args.args[1], args.args[2]));
    let offset = tri!(offset_from_arg(args.args[3]));
    tri!(check_pwrite(ctx, fd, offset, iov_total(&iovs) as u64));
    let data = tri!(gather_iovecs(ctx, &iovs));
    vfs.pwrite(ctx.thread, fd_table, fd, offset, &data)
        .map(|n| n as u64)
        .into()
}
