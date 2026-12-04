//! `sendfile(2)` — copy between descriptors via positional reads of `in_fd`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SENDFILE as SYS_SENDFILE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SENDFILE as SYS_SENDFILE_X86_64;
use rvisor_kernel_fs::{OpenFlags, SeekFrom};

use crate::sys::_fs::{file_info, offset_from_arg, tri};
use crate::sys::_sock::{MAX_RW_COUNT, fd_from_arg, require_vfs, vfs_write_blocking};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sendfile";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SENDFILE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SENDFILE_X86_64 as usize);

const CHUNK: usize = 64 * 1024;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let out_fd = tri!(fd_from_arg(args.args[0]));
    let in_fd = tri!(fd_from_arg(args.args[1]));
    let off_ptr = args.args[2];
    let count = usize::try_from(args.args[3])
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT);

    let in_info = tri!(file_info(vfs, ctx.thread, fd_table, in_fd));
    let out_info = tri!(file_info(vfs, ctx.thread, fd_table, out_fd));
    if !in_info.flags.is_readable() || !out_info.flags.is_writable() {
        return Errno::EBADF.into();
    }
    if out_info.flags.contains(OpenFlags::APPEND) {
        return Errno::EINVAL.into();
    }
    let espipe_to_einval = |e: Errno| if e == Errno::ESPIPE { Errno::EINVAL } else { e };
    let mut pos = if off_ptr != 0 {
        let mut raw = [0u8; 8];
        tri!(ctx.copy_in(off_ptr, &mut raw));
        tri!(offset_from_arg(u64::from_le_bytes(raw)))
    } else {
        tri!(
            vfs.lseek(ctx.thread, fd_table, in_fd, SeekFrom::Current(0))
                .map_err(espipe_to_einval)
        )
    };

    let mut total = 0usize;
    let mut buf = vec![0u8; CHUNK.min(count)];
    let mut failure = None;
    while total < count {
        let want = (count - total).min(CHUNK);
        let n = match vfs.pread(ctx.thread, fd_table, in_fd, pos, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                failure = Some(SyscallOutcome::Error(espipe_to_einval(e)));
                break;
            }
        };
        match vfs_write_blocking(ctx, vfs, fd_table, out_fd, &buf[..n]) {
            Ok(w) => {
                pos += w as u64;
                total += w;
                if w < n {
                    break;
                }
            }
            Err(outcome) => {
                failure = Some(outcome);
                break;
            }
        }
    }
    if off_ptr != 0 {
        tri!(ctx.copy_out(off_ptr, &pos.to_le_bytes()));
    } else {
        let _ = vfs.lseek(ctx.thread, fd_table, in_fd, SeekFrom::Start(pos));
    }
    match failure {
        Some(outcome) if total == 0 => outcome,
        _ => SyscallOutcome::Return(total as u64),
    }
}
