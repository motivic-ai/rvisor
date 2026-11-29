//! `getdents64(2)` — read `struct linux_dirent64` records; `d_off` is the stable [`dir_cookie`].

use rvisor_kernel_arch::arm64::syscall::SYS_GETDENTS64 as SYS_GETDENTS64_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETDENTS64 as SYS_GETDENTS64_X86_64;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::dir_cookie;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getdents64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETDENTS64_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETDENTS64_X86_64 as usize);

/// Fixed `linux_dirent64` header: `d_ino` (8) + `d_off` (8) + `d_reclen` (2) + `d_type` (1).
const DIRENT64_HEADER: usize = 19;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let buf_ptr = args.args[1];
    let count = args.args[2] as u32 as usize;

    let pinned = tri!(fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd));
    let file = pinned.handle();
    let start = {
        let pin = ctx.thread.pin();
        vfs.file_table().offset(&pin, file)
    };
    let res = (|| {
        let start = start.ok_or(Errno::EBADF)?;
        let entries = vfs.readdir(ctx.thread, fd_table, fd, count / 24 + 1)?;
        let mut out = Vec::with_capacity(count.min(64 * 1024));
        let mut consumed = 0usize;
        let mut resume = start;
        for ent in &entries {
            let reclen = (DIRENT64_HEADER + ent.name.len() + 1).next_multiple_of(8);
            if out.len() + reclen > count {
                break;
            }
            consumed += 1;
            resume = dir_cookie(&ent.name);
            let rec_start = out.len();
            out.extend_from_slice(&ent.ino.to_le_bytes());
            out.extend_from_slice(&resume.to_le_bytes());
            out.extend_from_slice(&(reclen as u16).to_le_bytes());
            out.push(ent.d_type);
            out.extend_from_slice(&ent.name);
            out.resize(rec_start + reclen, 0);
        }
        let copied = if consumed == 0 && !entries.is_empty() {
            Err(Errno::EINVAL)
        } else {
            ctx.copy_out(buf_ptr, &out).map(|()| out.len())
        };
        // `readdir` advanced past every returned entry; rewind to what the guest received.
        let pin = ctx.thread.pin();
        if let Some(off) = vfs.file_table().offset_atomic(&pin, file) {
            let resume = if copied.is_ok() { resume } else { start };
            off.store(resume, core::sync::atomic::Ordering::Release);
        }
        copied
    })();
    vfs.unpin_file(ctx.thread, pinned);
    res.map(|n| n as u64).into()
}
