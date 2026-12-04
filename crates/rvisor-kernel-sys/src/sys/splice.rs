//! `splice(2)` — move data between a pipe and another descriptor (file, pipe, or socket).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SPLICE as SYS_SPLICE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SPLICE as SYS_SPLICE_X86_64;
use rvisor_kernel_fs::{FdTable, FileKind, OpenFlags, PollEvents, SeekFrom, Vfs};
use rvisor_kernel_table::RegisteredThread;

use crate::sys::_fs::{clamp_write_rlimit_fsize, file_info, offset_from_arg, tri};
use crate::sys::_sock::{
    MAX_RW_COUNT, fd_from_arg, is_fd_nonblock, queue_sigpipe, require_vfs, retry_fd_blocking,
    wait_for_fd_readiness,
};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "splice";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SPLICE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SPLICE_X86_64 as usize);

/// Non-blocking splice flag (`SPLICE_F_NONBLOCK`).
const SPLICE_F_NONBLOCK: u32 = 2;
/// Bounded per-call transfer chunk (matches standard 64 KiB Linux pipe capacity).
const SPLICE_CHUNK: usize = 64 * 1024;

fn poll_fd_readiness(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fd_table: &FdTable,
    fd: u32,
) -> Result<PollEvents, Errno> {
    let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
    let res = vfs.with_pinned_file_ops(thread, pinned.handle(), |ops, fctx| {
        Ok(ops.poll_readiness(fctx))
    });
    vfs.unpin_file(thread, pinned);
    res
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd_in = tri!(fd_from_arg(args.args[0]));
    let off_in_ptr = args.args[1];
    let fd_out = tri!(fd_from_arg(args.args[2]));
    let off_out_ptr = args.args[3];
    let len = usize::try_from(args.args[4])
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT);
    let flags = args.args[5] as u32;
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
    if out_info.flags.contains(OpenFlags::APPEND) {
        return Errno::EINVAL.into();
    }

    let in_is_pipe = in_info.kind == FileKind::PIPE;
    let out_is_pipe = out_info.kind == FileKind::PIPE;
    if !in_is_pipe && !out_is_pipe {
        return Errno::EINVAL.into();
    }

    if (in_is_pipe && off_in_ptr != 0) || (out_is_pipe && off_out_ptr != 0) {
        return Errno::ESPIPE.into();
    }

    // Splicing a pipe to itself is rejected with `EINVAL`.
    if in_is_pipe && out_is_pipe && in_info.meta.backend_id == out_info.meta.backend_id {
        return Errno::EINVAL.into();
    }

    // Linux `signalfd` defines neither `.splice_read` nor `.splice_write`.
    if in_info.kind == FileKind::SIGNALFD || out_info.kind == FileKind::SIGNALFD {
        return Errno::EINVAL.into();
    }

    // Resolve optional explicit offsets and verify seekability of non-pipe descriptors.
    let in_pos = if off_in_ptr != 0 {
        tri!(vfs.lseek(ctx.thread, fd_table, fd_in, SeekFrom::Current(0)));
        let mut raw = [0u8; 8];
        tri!(ctx.copy_in(off_in_ptr, &mut raw));
        let pos = tri!(offset_from_arg(u64::from_le_bytes(raw)));
        if pos
            .checked_add(len as u64)
            .is_none_or(|end| end > i64::MAX as u64)
        {
            return Errno::EINVAL.into();
        }
        Some(pos)
    } else {
        None
    };

    let out_pos = if off_out_ptr != 0 {
        tri!(vfs.lseek(ctx.thread, fd_table, fd_out, SeekFrom::Current(0)));
        let mut raw = [0u8; 8];
        tri!(ctx.copy_in(off_out_ptr, &mut raw));
        let pos = tri!(offset_from_arg(u64::from_le_bytes(raw)));
        if pos
            .checked_add(len as u64)
            .is_none_or(|end| end > i64::MAX as u64)
        {
            return Errno::EINVAL.into();
        }
        Some(pos)
    } else {
        None
    };

    if len == 0 {
        return SyscallOutcome::Return(0);
    }

    // Ensure `fd_out` has writable space before draining `fd_in`, and bound pipe outputs to
    // available free space so partial writes / interrupted waits never lose drained bytes.
    let out_space = if out_is_pipe {
        let nonblock =
            splice_nonblock || is_fd_nonblock(vfs, ctx.thread, fd_table, fd_out).unwrap_or(true);
        match vfs.pipe_store().wait_writable(
            out_info.meta.backend_id,
            1,
            nonblock,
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
        }
    } else {
        if in_pos.is_none() && out_pos.is_none() {
            loop {
                let ev = tri!(poll_fd_readiness(vfs, ctx.thread, fd_table, fd_out));
                if !(ev & (PollEvents::OUT | PollEvents::ERR | PollEvents::HUP)).is_empty() {
                    break;
                }
                let nonblock = splice_nonblock
                    || is_fd_nonblock(vfs, ctx.thread, fd_table, fd_out).unwrap_or(true);
                if nonblock {
                    return Errno::EAGAIN.into();
                }
                if let Err(outcome) = wait_for_fd_readiness(ctx, fd_out, PollEvents::OUT) {
                    return outcome;
                }
            }
        }
        SPLICE_CHUNK
    };

    let mut want = len.min(SPLICE_CHUNK).min(out_space);
    if !out_is_pipe {
        want = tri!(clamp_write_rlimit_fsize(
            ctx, vfs, fd_table, fd_out, out_pos, want
        ));
    }
    let mut buf = vec![0u8; want];

    let read_n = if let Some(pos) = in_pos {
        match vfs.pread(ctx.thread, fd_table, fd_in, pos, &mut buf) {
            Ok(0) => return SyscallOutcome::Return(0),
            Ok(n) => n,
            Err(err) => return err.into(),
        }
    } else {
        match retry_fd_blocking(ctx, fd_in, PollEvents::IN, splice_nonblock, |ctx| {
            vfs.read(ctx.thread, fd_table, fd_in, &mut buf)
        }) {
            Ok(0) => return SyscallOutcome::Return(0),
            Ok(n) => n,
            Err(outcome) => return outcome,
        }
    };

    let written = if let Some(pos) = out_pos {
        let mut total = 0usize;
        while total < read_n {
            match vfs.pwrite(
                ctx.thread,
                fd_table,
                fd_out,
                pos + total as u64,
                &buf[total..read_n],
            ) {
                Ok(0) => break,
                Ok(w) => total += w,
                Err(err) => {
                    if total > 0 {
                        break;
                    }
                    return err.into();
                }
            }
        }
        total
    } else if in_pos.is_some() {
        match retry_fd_blocking(ctx, fd_out, PollEvents::OUT, splice_nonblock, |ctx| {
            vfs.write(ctx.thread, fd_table, fd_out, &buf[..read_n])
        }) {
            Ok(w) => w,
            Err(SyscallOutcome::Error(Errno::EPIPE)) => {
                queue_sigpipe(ctx);
                return Errno::EPIPE.into();
            }
            Err(outcome) => return outcome,
        }
    } else {
        let mut total = 0usize;
        while total < read_n {
            match retry_fd_blocking(ctx, fd_out, PollEvents::OUT, splice_nonblock, |ctx| {
                vfs.write(ctx.thread, fd_table, fd_out, &buf[total..read_n])
            }) {
                Ok(0) => break,
                Ok(w) => total += w,
                Err(SyscallOutcome::Error(Errno::EPIPE)) => {
                    queue_sigpipe(ctx);
                    if total > 0 {
                        break;
                    }
                    return Errno::EPIPE.into();
                }
                Err(outcome) => {
                    if total > 0 {
                        break;
                    }
                    return outcome;
                }
            }
        }
        total
    };

    if let Some(pos) = in_pos {
        let next = pos + written as u64;
        tri!(ctx.copy_out(off_in_ptr, &next.to_le_bytes()));
    }
    if let Some(pos) = out_pos {
        let next = pos + written as u64;
        tri!(ctx.copy_out(off_out_ptr, &next.to_le_bytes()));
    }

    SyscallOutcome::Return(written as u64)
}
