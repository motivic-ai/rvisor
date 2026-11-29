//! `writev(2)` — gather guest `iovec` entries for stdout (`fd 1`) and stderr (`fd 2`)
//! and write them to `rvisor_kernel_core::host().write_console(...)` (Rule H1).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_WRITEV as SYS_WRITEV_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_WRITEV as SYS_WRITEV_X86_64;
use rvisor_kernel_core::host;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "writev";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_WRITEV_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_WRITEV_X86_64 as usize);

/// Linux `UIO_MAXIOV` (`1024`).
const UIO_MAXIOV: usize = 1024;
/// Linux `MAX_RW_COUNT` (`0x7fff_f000`).
const MAX_RW_COUNT: usize = 0x7fff_f000;
/// Size in bytes of a 64-bit Linux `struct iovec` (`iov_base: u64, iov_len: u64`).
const IOVEC_SIZE: usize = 16;
/// Bounded stack chunk buffer for copying guest console output.
const WRITE_CHUNK_SIZE: usize = 4096;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let fd = args.args[0] as i32;
    let iov_ptr = args.args[1];
    let iovcnt_raw = args.args[2];

    if fd != 1 && fd != 2 {
        return Errno::EBADF.into();
    }
    if iovcnt_raw > UIO_MAXIOV as u64 {
        return Errno::EINVAL.into();
    }
    let iovcnt = iovcnt_raw as usize;
    if iovcnt == 0 {
        return SyscallOutcome::Return(0);
    }

    // Bulk-read and validate the entire iovec array in a single `copy_in`,
    // matching Linux's `rw_copy_check_uvector` (`ssize_t` overflow check -> `-EINVAL`).
    let total_iov_bytes = iovcnt * IOVEC_SIZE;
    if iov_ptr.checked_add(total_iov_bytes as u64).is_none() {
        return Errno::EFAULT.into();
    }
    let mut raw_iovs = vec![0u8; total_iov_bytes];
    if let Err(err) = ctx.copy_in(iov_ptr, &mut raw_iovs) {
        return err.into();
    }

    let mut iovs = Vec::with_capacity(iovcnt);
    let mut total_requested: u64 = 0;
    for chunk in raw_iovs.as_chunks::<IOVEC_SIZE>().0 {
        let base = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        if len > isize::MAX as u64 {
            return Errno::EINVAL.into();
        }
        let Some(next_total) = total_requested.checked_add(len) else {
            return Errno::EINVAL.into();
        };
        if next_total > isize::MAX as u64 {
            return Errno::EINVAL.into();
        }
        total_requested = next_total;
        iovs.push((base, len));
    }

    if total_requested == 0 {
        return SyscallOutcome::Return(0);
    }

    let mut chunk = [0u8; WRITE_CHUNK_SIZE];
    let mut total_written = 0usize;

    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        let remaining_cap = MAX_RW_COUNT.saturating_sub(total_written);
        if remaining_cap == 0 {
            break;
        }
        let entry_len = usize::try_from(len)
            .unwrap_or(remaining_cap)
            .min(remaining_cap);
        let mut entry_written = 0usize;
        while entry_written < entry_len {
            let Some(addr) = base.checked_add(entry_written as u64) else {
                return if total_written == 0 {
                    Errno::EFAULT.into()
                } else {
                    SyscallOutcome::Return(total_written as u64)
                };
            };
            let n = (entry_len - entry_written).min(WRITE_CHUNK_SIZE);
            if let Err(err) = ctx.copy_in(addr, &mut chunk[..n]) {
                return if total_written == 0 {
                    err.into()
                } else {
                    SyscallOutcome::Return(total_written as u64)
                };
            }
            host().write_console(&chunk[..n]);
            entry_written += n;
            total_written += n;
        }
    }

    SyscallOutcome::Return(total_written as u64)
}
