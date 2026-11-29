//! `mmap(2)` — anonymous and file-backed guest memory mapping enforcing Rule H2 and alignment.
//!
//! File mappings over an F3 `FileContent` (ExtentFs) are true `MAP_PRIVATE` / `MAP_SHARED`
//! mappings. Files without one (TmpFs / MemFs) support `MAP_PRIVATE` as a snapshot copied
//! into anonymous memory; `MAP_SHARED` on them is `ENODEV` until those filesystems are
//! `FileContent`-backed. Custom file kinds (devices) answer through `FileOps::mmap` with a
//! host descriptor the platform maps `MAP_SHARED` at the guest address.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_arch::arm64::syscall::SYS_MMAP;
use rvisor_kernel_fs::{CHAR_DEV_ZERO, FileKind, MmapRequest};

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mmap";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MMAP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(9);

const MAP_SHARED_VALIDATE: u32 = 0x03;
const MAP_TYPE: u32 = 0x0f;
/// Flags Linux accepts and ignores (or that only affect residency hints).
const MAP_IGNORED: u32 = 0x0800 /* DENYWRITE */
    | 0x1000 /* EXECUTABLE */
    | 0x2000 /* LOCKED */
    | 0x4000 /* NORESERVE */
    | 0x8000 /* POPULATE */
    | 0x1_0000 /* NONBLOCK */;
/// Snapshot copy chunk for files without `FileContent`.
const COPY_CHUNK: usize = 64 * 1024;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    let Ok(prot) = u32::try_from(args.args[2]) else {
        return Errno::EINVAL.into();
    };
    let Ok(flags) = u32::try_from(args.args[3]) else {
        return Errno::EINVAL.into();
    };
    let fd = args.args[4] as i32;
    let offset = args.args[5];

    if len == 0 {
        return Errno::EINVAL.into();
    }
    if !offset.is_multiple_of(ctx.mm.layout().page_size) {
        return Errno::EINVAL.into();
    }
    if (flags & MAP_ANONYMOUS) == 0 {
        return mmap_fd(ctx, addr, len, prot, flags, fd, offset);
    }

    match ctx
        .mm
        .mmap_anonymous_abi(ctx.thread, ctx.address_space, addr, len, prot, flags)
    {
        Ok(mapped_addr) => SyscallOutcome::Return(mapped_addr),
        Err(err) => err.to_errno().into(),
    }
}

fn mmap_fd(
    ctx: &mut SyscallCtx<'_>,
    addr: u64,
    len: u64,
    prot: u32,
    flags: u32,
    fd: i32,
    offset: u64,
) -> SyscallOutcome {
    let Ok(fd) = u32::try_from(fd) else {
        return Errno::EBADF.into();
    };
    let Ok((vfs, fd_table)) = require_vfs(ctx) else {
        return Errno::EBADF.into();
    };
    let shared = match flags & MAP_TYPE {
        MAP_SHARED | MAP_SHARED_VALIDATE => true,
        MAP_PRIVATE => false,
        _ => return Errno::EINVAL.into(),
    };
    let flags = (flags & !(MAP_TYPE | MAP_IGNORED)) | if shared { MAP_SHARED } else { MAP_PRIVATE };

    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    if !info.flags.is_readable() {
        return if info.flags.contains(rvisor_kernel_fs::OpenFlags::PATH) {
            Errno::EBADF.into()
        } else {
            Errno::EACCES.into()
        };
    }
    if shared && prot & PROT_WRITE != 0 && !info.flags.is_writable() {
        return Errno::EACCES.into();
    }
    match info.kind {
        FileKind::REGULAR | FileKind::EXTENT_FILE | FileKind::MEMFD => {}
        FileKind::CHAR_DEV if info.meta.backend_id == CHAR_DEV_ZERO => {
            return ctx
                .mm
                .mmap_anonymous_abi(
                    ctx.thread,
                    ctx.address_space,
                    addr,
                    len,
                    prot,
                    flags | MAP_ANONYMOUS,
                )
                .map_err(|e| e.to_errno())
                .into();
        }
        kind if kind.raw() >= FileKind::CUSTOM_BASE => {
            let req = MmapRequest {
                addr,
                len,
                prot,
                flags,
                offset,
            };
            let map = tri!(vfs.mmap_device(ctx.thread, fd_table, fd, &req));
            return ctx
                .mm
                .mmap_device_abi(
                    ctx.thread,
                    ctx.address_space,
                    addr,
                    len,
                    prot,
                    flags,
                    info.flags.is_writable(),
                    map,
                )
                .map_err(|e| e.to_errno())
                .into();
        }
        _ => return Errno::ENODEV.into(),
    }

    if let Some(fc) = tri!(vfs.file_content_for_fd(ctx.thread, fd_table, fd)) {
        return ctx
            .mm
            .mmap_file_abi(
                ctx.thread,
                ctx.address_space,
                addr,
                len,
                prot,
                flags,
                fc,
                offset,
                !shared || info.flags.is_writable(),
            )
            .map_err(|e| e.to_errno())
            .into();
    }
    if shared {
        return Errno::ENODEV.into();
    }
    mmap_snapshot(ctx, addr, len, prot, flags, fd, offset)
}

/// Map a private snapshot and fill it from the file at `offset` (bytes past EOF stay zero).
fn mmap_snapshot(
    ctx: &mut SyscallCtx<'_>,
    addr: u64,
    len: u64,
    prot: u32,
    flags: u32,
    fd: u32,
    offset: u64,
) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let va = tri!(
        ctx.mm
            .mmap_file_snapshot_abi(
                ctx.thread,
                ctx.address_space,
                addr,
                len,
                PROT_READ | PROT_WRITE,
                flags,
            )
            .map_err(|e| e.to_errno())
    );
    let fill = (|| {
        let mut buf = vec![0u8; COPY_CHUNK.min(len as usize)];
        let mut done = 0u64;
        while done < len {
            let want = ((len - done) as usize).min(COPY_CHUNK);
            let n = vfs.pread(ctx.thread, fd_table, fd, offset + done, &mut buf[..want])?;
            if n == 0 {
                break;
            }
            ctx.copy_out(va + done, &buf[..n])?;
            done += n as u64;
        }
        if prot != PROT_READ | PROT_WRITE {
            ctx.mm
                .mprotect_abi(ctx.thread, ctx.address_space, va, len, prot)
                .map_err(|e| e.to_errno())?;
        }
        Ok(va)
    })();
    if fill.is_err() {
        let _ = ctx.mm.munmap(ctx.thread, ctx.address_space, va, len);
    }
    fill.into()
}
