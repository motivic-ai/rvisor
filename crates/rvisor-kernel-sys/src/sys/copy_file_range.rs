//! `copy_file_range(2)` — copy between two regular files inside the kernel.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_COPY_FILE_RANGE as SYS_COPY_FILE_RANGE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_COPY_FILE_RANGE as SYS_COPY_FILE_RANGE_X86_64;
use rvisor_kernel_fs::{FileKind, OpenFlags, SeekFrom};

use crate::sys::_fs::{file_info, offset_from_arg, tri};
use crate::sys::_sock::{MAX_RW_COUNT, fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "copy_file_range";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_COPY_FILE_RANGE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_COPY_FILE_RANGE_X86_64 as usize);

const CHUNK: usize = 64 * 1024;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let in_fd = tri!(fd_from_arg(args.args[0]));
    let out_fd = tri!(fd_from_arg(args.args[2]));
    let (in_off_ptr, out_off_ptr) = (args.args[1], args.args[3]);
    let count = usize::try_from(args.args[4])
        .unwrap_or(MAX_RW_COUNT)
        .min(MAX_RW_COUNT);
    if args.args[5] as u32 != 0 {
        return Errno::EINVAL.into();
    }
    let thread = &*ctx.thread;
    let in_info = tri!(file_info(vfs, thread, fd_table, in_fd));
    let out_info = tri!(file_info(vfs, thread, fd_table, out_fd));
    if in_info.kind == FileKind::DIRECTORY || out_info.kind == FileKind::DIRECTORY {
        return Errno::EISDIR.into();
    }
    let regular = |k: FileKind| {
        matches!(
            k,
            FileKind::REGULAR | FileKind::EXTENT_FILE | FileKind::MEMFD
        )
    };
    if !regular(in_info.kind) || !regular(out_info.kind) {
        return Errno::EINVAL.into();
    }
    if !in_info.flags.is_readable()
        || !out_info.flags.is_writable()
        || out_info.flags.contains(OpenFlags::APPEND)
    {
        return Errno::EBADF.into();
    }
    let start = |fd: u32, ptr: u64| -> Result<u64, Errno> {
        if ptr == 0 {
            return vfs.lseek(thread, fd_table, fd, SeekFrom::Current(0));
        }
        let mut raw = [0u8; 8];
        ctx.copy_in(ptr, &mut raw)?;
        offset_from_arg(u64::from_le_bytes(raw))
    };
    let mut in_pos = tri!(start(in_fd, in_off_ptr));
    let mut out_pos = tri!(start(out_fd, out_off_ptr));
    // Linux `generic_copy_file_checks`: shorten to the input's EOF, then refuse overlap.
    let in_size = tri!(vfs.fstat(thread, fd_table, in_fd)).size;
    let count = count.min(usize::try_from(in_size.saturating_sub(in_pos)).unwrap_or(usize::MAX));
    let id = |m: &rvisor_kernel_fs::FileDescMeta| (m.mount, m.inode, m.backend_id);
    let same_file = id(&in_info.meta) == id(&out_info.meta);
    if same_file
        && in_pos < out_pos.saturating_add(count as u64)
        && out_pos < in_pos.saturating_add(count as u64)
    {
        return Errno::EINVAL.into();
    }

    let mut total = 0usize;
    let mut buf = vec![0u8; CHUNK.min(count)];
    let mut failure = None;
    while total < count {
        let want = (count - total).min(CHUNK);
        let n = match vfs.pread(thread, fd_table, in_fd, in_pos, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                failure = Some(e);
                break;
            }
        };
        match vfs.pwrite(thread, fd_table, out_fd, out_pos, &buf[..n]) {
            Ok(w) => {
                in_pos += w as u64;
                out_pos += w as u64;
                total += w;
                if w < n {
                    break;
                }
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    for (fd, ptr, pos) in [(in_fd, in_off_ptr, in_pos), (out_fd, out_off_ptr, out_pos)] {
        if ptr != 0 {
            tri!(ctx.copy_out(ptr, &pos.to_le_bytes()));
        } else {
            let _ = vfs.lseek(thread, fd_table, fd, SeekFrom::Start(pos));
        }
    }
    match failure {
        Some(e) if total == 0 => e.into(),
        _ => SyscallOutcome::Return(total as u64),
    }
}
