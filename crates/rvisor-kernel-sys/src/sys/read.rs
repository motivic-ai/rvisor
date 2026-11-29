//! `read(2)` — read bytes from an open VFS file descriptor into guest memory.

use rvisor_kernel_arch::arm64::syscall::SYS_READ as SYS_READ_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_READ as SYS_READ_X86_64;

use crate::sys::_sock::{MAX_RW_COUNT, MAX_SOCK_IO, fd_from_arg, require_vfs, vfs_read_blocking};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "read";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_READ_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_READ_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let buf_ptr = args.args[1];
    let count_raw = args.args[2];

    if count_raw == 0 {
        return match vfs.read(ctx.thread, fd_table, fd, &mut []) {
            Ok(n) => SyscallOutcome::Return(n as u64),
            Err(err) => err.into(),
        };
    }
    if buf_ptr == 0 {
        return rvisor_kernel_abi::errno::Errno::EFAULT.into();
    }

    let len = usize::try_from(count_raw)
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT)
        .min(MAX_SOCK_IO);
    let mut buf = vec![0u8; len];

    let n = match vfs_read_blocking(ctx, vfs, fd_table, fd, &mut buf) {
        Ok(n) => n,
        Err(outcome) => return outcome,
    };

    if n > 0
        && let Err(err) = ctx.copy_out(buf_ptr, &buf[..n])
    {
        return err.into();
    }

    SyscallOutcome::Return(n as u64)
}
