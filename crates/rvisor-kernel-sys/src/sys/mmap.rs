//! `mmap(2)` — anonymous and file-backed guest memory mapping enforcing Rule H2 and alignment.
//!
//! File mappings over an F3 `FileContent` (ExtentFs) are true `MAP_PRIVATE` / `MAP_SHARED`
//! mappings. Files without one (TmpFs / MemFs) support `MAP_PRIVATE` as a snapshot copied
//! into anonymous memory; `MAP_SHARED` on them is `ENODEV` until those filesystems are
//! `FileContent`-backed.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, MAP_STACK, PROT_READ,
    PROT_WRITE,
};
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::syscall::SYS_MMAP;
use rvisor_kernel_fs::{CHAR_DEV_ZERO, FileKind};

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::require_vfs;
use crate::sys::_task::over_data_limit;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mmap";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MMAP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(9);

const MAP_SHARED_VALIDATE: u32 = 0x03;
const MAP_TYPE: u32 = 0x0f;
const MAP_32BIT: u32 = 0x40;
const MAP_GROWSDOWN: u32 = 0x0100;
const MAP_HUGETLB: u32 = 0x4_0000;
/// Linux `LEGACY_MAP_MASK`: what `MAP_SHARED_VALIDATE` accepts. Of these, only the
/// fixed-address, anonymous, stack and huge-page bits change what is mapped here.
const LEGACY_MAP_MASK: u32 = MAP_SHARED
    | MAP_PRIVATE
    | MAP_FIXED
    | MAP_ANONYMOUS
    | 0x0800 /* DENYWRITE */
    | 0x1000 /* EXECUTABLE */
    | 0x400_0000 /* UNINITIALIZED */
    | MAP_GROWSDOWN
    | 0x2000 /* LOCKED */
    | 0x4000 /* NORESERVE */
    | 0x8000 /* POPULATE */
    | 0x1_0000 /* NONBLOCK */
    | MAP_STACK
    | MAP_HUGETLB;
const EOVERFLOW: Errno = Errno(75);
/// `MAP_32BIT` places the mapping in the 2 GiB below this, from 1 GiB up (Linux x86-64).
const LOW_2G: u64 = 0x8000_0000;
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

    let page = ctx.mm.layout().page_size;
    if len == 0 || !offset.is_multiple_of(page) {
        return Errno::EINVAL.into();
    }
    let flags = tri!(map_flags(flags));
    // Linux `may_expand_vm`: private writable mappings other than stacks are data.
    if prot & PROT_WRITE != 0 && flags & (MAP_SHARED | MAP_STACK) == 0 {
        let data = ctx.mm.data_vm(ctx.address_space).unwrap_or(0);
        if over_data_limit(ctx, data.saturating_add(len.div_ceil(page).saturating_mul(page))) {
            return Errno::ENOMEM.into();
        }
    }
    if (flags & MAP_ANONYMOUS) == 0 {
        return mmap_fd(ctx, addr, len, prot, flags, fd, offset);
    }
    if flags & MAP_SHARED != 0 && flags & MAP_GROWSDOWN != 0 {
        return Errno::EINVAL.into();
    }
    let low = flags & MAP_32BIT != 0 && ctx.mm.arch() == ArchKind::X86_64;
    let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    let hint = if low && !fixed && addr == 0 { LOW_2G / 2 } else { addr };
    let flags = flags & !(MAP_32BIT | MAP_GROWSDOWN);
    let va = tri!(
        ctx.mm
            .mmap_anonymous_abi(ctx.thread, ctx.address_space, hint, len, prot, flags)
            .map_err(|e| e.to_errno())
    );
    if low && !fixed && addr == 0 && va + len.div_ceil(page) * page > LOW_2G {
        let _ = ctx.mm.munmap(ctx.thread, ctx.address_space, va, len);
        return Errno::ENOMEM.into();
    }
    SyscallOutcome::Return(va)
}

/// Linux `do_mmap`'s flag rules: the map type (`MAP_SHARED_VALIDATE` refuses flags it
/// does not know with `EOPNOTSUPP`), unknown flags otherwise ignored, and the hint-only
/// flags (`MAP_LOCKED`, `MAP_NORESERVE`, `MAP_POPULATE`, ...) dropped.
fn map_flags(flags: u32) -> Result<u32, Errno> {
    let kind = match flags & MAP_TYPE {
        MAP_SHARED => MAP_SHARED,
        MAP_SHARED_VALIDATE if flags & !LEGACY_MAP_MASK != 0 => return Err(Errno::EOPNOTSUPP),
        MAP_SHARED_VALIDATE => MAP_SHARED,
        MAP_PRIVATE => MAP_PRIVATE,
        _ => return Err(Errno::EINVAL),
    };
    let kept = MAP_FIXED
        | MAP_ANONYMOUS
        | MAP_32BIT
        | MAP_GROWSDOWN
        | MAP_STACK
        | MAP_HUGETLB
        | MAP_FIXED_NOREPLACE;
    Ok(kind | (flags & kept))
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
    let shared = flags & MAP_SHARED != 0;
    let flags = flags & !(MAP_32BIT | MAP_GROWSDOWN);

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
        // Linux `file_mmap_ok`: the end must fit in `MAX_LFS_FILESIZE`.
        FileKind::REGULAR | FileKind::EXTENT_FILE | FileKind::MEMFD
            if offset > i64::MAX as u64 || len > i64::MAX as u64 - offset =>
        {
            return EOVERFLOW.into();
        }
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
