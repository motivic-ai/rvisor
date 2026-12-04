//! `vmsplice(2)` — splice user pages (`iovec` array) into or out of a pipe.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_VMSPLICE as SYS_VMSPLICE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_VMSPLICE as SYS_VMSPLICE_X86_64;
use rvisor_kernel_fs::{FileKind, OpenFlags, PollEvents};

use crate::sys::_fs::{
    file_info, gather_iovecs_capped, iov_total, read_iovecs, scatter_iovecs, tri,
};
use crate::sys::_sock::{MAX_RW_COUNT, fd_from_arg, queue_sigpipe, require_vfs, retry_fd_blocking};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "vmsplice";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_VMSPLICE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_VMSPLICE_X86_64 as usize);

/// Non-blocking flag (`SPLICE_F_NONBLOCK`).
const SPLICE_F_NONBLOCK: u32 = 2;
/// Bounded per-call transfer chunk (matches standard 64 KiB Linux pipe capacity).
const VMSPLICE_CHUNK: usize = 64 * 1024;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let iov_ptr = args.args[1];
    let nr_segs = args.args[2];
    let flags = args.args[3] as u32;
    let splice_nonblock = (flags & SPLICE_F_NONBLOCK) != 0;

    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    if info.flags.contains(OpenFlags::PATH) || info.kind != FileKind::PIPE {
        return Errno::EBADF.into();
    }

    let iovs = tri!(read_iovecs(ctx, iov_ptr, nr_segs));
    let total = iov_total(&iovs).min(MAX_RW_COUNT);
    if total == 0 {
        return SyscallOutcome::Return(0);
    }

    if info.flags.is_writable() {
        let data = tri!(gather_iovecs_capped(ctx, &iovs, total.min(VMSPLICE_CHUNK)));
        if data.is_empty() {
            return SyscallOutcome::Return(0);
        }
        match retry_fd_blocking(ctx, fd, PollEvents::OUT, splice_nonblock, |ctx| {
            vfs.write(ctx.thread, fd_table, fd, &data)
        }) {
            Ok(written) => SyscallOutcome::Return(written as u64),
            Err(SyscallOutcome::Error(Errno::EPIPE)) => {
                queue_sigpipe(ctx);
                Errno::EPIPE.into()
            }
            Err(outcome) => outcome,
        }
    } else if info.flags.is_readable() {
        let mut buf = vec![0u8; total.min(VMSPLICE_CHUNK)];
        let read_n = match retry_fd_blocking(ctx, fd, PollEvents::IN, splice_nonblock, |ctx| {
            vfs.read(ctx.thread, fd_table, fd, &mut buf)
        }) {
            Ok(0) => return SyscallOutcome::Return(0),
            Ok(n) => n,
            Err(outcome) => return outcome,
        };
        let copied = tri!(scatter_iovecs(ctx, &iovs, &buf[..read_n]));
        SyscallOutcome::Return(copied as u64)
    } else {
        Errno::EBADF.into()
    }
}
