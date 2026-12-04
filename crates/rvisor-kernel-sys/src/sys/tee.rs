//! `tee(2)` — duplicate data between two pipes without consuming the source pipe.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_TEE as SYS_TEE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_TEE as SYS_TEE_X86_64;
use rvisor_kernel_fs::{FileKind, OpenFlags, PollEvents};

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::{
    MAX_RW_COUNT, fd_from_arg, is_fd_nonblock, queue_sigpipe, require_vfs, retry_fd_blocking,
};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "tee";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_TEE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_TEE_X86_64 as usize);

/// Non-blocking flag (`SPLICE_F_NONBLOCK`).
const SPLICE_F_NONBLOCK: u32 = 2;
/// Bounded per-call transfer chunk (matches standard 64 KiB Linux pipe capacity).
const TEE_CHUNK: usize = 64 * 1024;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd_in = tri!(fd_from_arg(args.args[0]));
    let fd_out = tri!(fd_from_arg(args.args[1]));
    let len = usize::try_from(args.args[2])
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT);
    let flags = args.args[3] as u32;
    let splice_nonblock = (flags & SPLICE_F_NONBLOCK) != 0;

    let in_info = tri!(file_info(vfs, ctx.thread, fd_table, fd_in));
    let out_info = tri!(file_info(vfs, ctx.thread, fd_table, fd_out));

    if !in_info.flags.is_readable()
        || in_info.flags.contains(OpenFlags::PATH)
        || !out_info.flags.is_writable()
        || out_info.flags.contains(OpenFlags::PATH)
    {
        return Errno::EBADF.into();
    }

    if in_info.kind != FileKind::PIPE || out_info.kind != FileKind::PIPE {
        return Errno::EINVAL.into();
    }

    // Teeing a pipe to itself is rejected with `EINVAL`.
    if in_info.meta.backend_id == out_info.meta.backend_id {
        return Errno::EINVAL.into();
    }

    if len == 0 {
        return SyscallOutcome::Return(0);
    }

    // Wait for writable space in `fd_out` first (and detect broken pipe -> EPIPE + SIGPIPE).
    let out_nonblock =
        splice_nonblock || is_fd_nonblock(vfs, ctx.thread, fd_table, fd_out).unwrap_or(true);
    let out_space = match vfs.pipe_store().wait_writable(
        out_info.meta.backend_id,
        1,
        out_nonblock,
        ctx.owner,
        ctx.thread,
    ) {
        Ok(space) => space,
        Err(Errno::EPIPE) => {
            queue_sigpipe(ctx);
            return Errno::EPIPE.into();
        }
        Err(Errno::EINTR) => return RestartKind::Sys.into(),
        Err(Errno::ERESTARTNOINTR) => return RestartKind::StopTheWorld.into(),
        Err(err) => return err.into(),
    };

    let want = len.min(TEE_CHUNK).min(out_space);
    let mut buf = vec![0u8; want];

    let peeked = match retry_fd_blocking(ctx, fd_in, PollEvents::IN, splice_nonblock, |_ctx| {
        vfs.pipe_store().try_peek(in_info.meta.backend_id, &mut buf)
    }) {
        Ok(0) => return SyscallOutcome::Return(0),
        Ok(n) => n,
        Err(outcome) => return outcome,
    };

    let written = match retry_fd_blocking(ctx, fd_out, PollEvents::OUT, splice_nonblock, |ctx| {
        vfs.write(ctx.thread, fd_table, fd_out, &buf[..peeked])
    }) {
        Ok(w) => w,
        Err(SyscallOutcome::Error(Errno::EPIPE)) => {
            queue_sigpipe(ctx);
            return Errno::EPIPE.into();
        }
        Err(outcome) => return outcome,
    };

    SyscallOutcome::Return(written as u64)
}
