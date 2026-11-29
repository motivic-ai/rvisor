//! `write(2)` — VFS/socket write when `fd` is present in an attached `FdTable`,
//! with G1 console fast path for stdout (`fd 1`) and stderr (`fd 2`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_WRITE as SYS_WRITE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_WRITE as SYS_WRITE_X86_64;
use rvisor_kernel_core::host;

use crate::sys::_sock::{
    MAX_RW_COUNT, MAX_SOCK_IO, fd_exists, queue_sigpipe, vfs_write_blocking,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "write";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_WRITE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_WRITE_X86_64 as usize);

/// Bounded stack chunk buffer for copying guest console output.
const WRITE_CHUNK_SIZE: usize = 4096;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let fd = args.args[0] as i32;
    let buf_ptr = args.args[1];
    let count = args.args[2];

    if let (Some(vfs), Some(fd_table)) = (ctx.vfs, ctx.fd_table)
        && let Ok(fd_u32) = u32::try_from(fd)
        && fd_exists(fd_table, fd_u32)
    {
        if count == 0 {
            return match vfs.write(ctx.thread, fd_table, fd_u32, &[]) {
                Ok(n) => SyscallOutcome::Return(n as u64),
                Err(Errno::EPIPE) => {
                    queue_sigpipe(ctx);
                    Errno::EPIPE.into()
                }
                Err(err) => err.into(),
            };
        }
        let total = usize::try_from(count)
            .unwrap_or(MAX_RW_COUNT)
            .min(MAX_RW_COUNT)
            .min(MAX_SOCK_IO);
        let mut data = vec![0u8; total];
        let mut copied = 0usize;
        while copied < total {
            let Some(addr) = buf_ptr.checked_add(copied as u64) else {
                if copied == 0 {
                    return Errno::EFAULT.into();
                }
                break;
            };
            let n = (total - copied).min(WRITE_CHUNK_SIZE);
            if let Err(err) = ctx.copy_in(addr, &mut data[copied..copied + n]) {
                if copied == 0 {
                    return err.into();
                }
                break;
            }
            copied += n;
        }
        return match vfs_write_blocking(ctx, vfs, fd_table, fd_u32, &data[..copied]) {
            Ok(n) => SyscallOutcome::Return(n as u64),
            Err(outcome) => outcome,
        };
    }

    if fd != 1 && fd != 2 {
        return Errno::EBADF.into();
    }
    if count == 0 {
        return SyscallOutcome::Return(0);
    }

    let total = usize::try_from(count)
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT);
    let mut chunk = [0u8; WRITE_CHUNK_SIZE];
    let mut written = 0usize;

    while written < total {
        let Some(addr) = buf_ptr.checked_add(written as u64) else {
            return if written == 0 {
                Errno::EFAULT.into()
            } else {
                SyscallOutcome::Return(written as u64)
            };
        };
        let n = (total - written).min(WRITE_CHUNK_SIZE);
        if let Err(err) = ctx.copy_in(addr, &mut chunk[..n]) {
            return if written == 0 {
                err.into()
            } else {
                SyscallOutcome::Return(written as u64)
            };
        }
        host().write_console(&chunk[..n]);
        written += n;
    }

    SyscallOutcome::Return(written as u64)
}
