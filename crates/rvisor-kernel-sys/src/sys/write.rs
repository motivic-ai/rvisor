//! `write(2)` — G1 console sink for stdout (`fd 1`) and stderr (`fd 2`).
//!
//! Copies bytes from guest memory through `rvisor-kernel-mm` in bounded chunks
//! and emits them via `rvisor_kernel_core::host().write_console(...)` (Rule H1).
//! Other file descriptors return `-EBADF` until the M2 FD table lands.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_WRITE;
use rvisor_kernel_core::host;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "write";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_WRITE as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(1);

/// Linux `MAX_RW_COUNT` (`0x7fff_f000`).
const MAX_RW_COUNT: usize = 0x7fff_f000;
/// Bounded stack chunk buffer for copying guest console output.
const WRITE_CHUNK_SIZE: usize = 4096;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let fd = args.args[0] as i32;
    let buf_ptr = args.args[1];
    let count = args.args[2];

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
