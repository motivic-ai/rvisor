//! `mmap(2)` — anonymous and file-backed guest memory mapping enforcing Rule H2 and alignment.
//!
//! File mappings are true `MAP_PRIVATE` / `MAP_SHARED` mappings of the file's F3
//! `FileContent` (ExtentFs, and TmpFs / MemFs when the VFS's content host is the
//! sandbox `MmManager`); a regular file without one is `ENODEV`. Custom file kinds
//! (devices) answer through `FileOps::mmap` with a host descriptor the platform maps
//! `MAP_SHARED` at the guest address.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, MAP_STACK, PROT_WRITE,
};
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::syscall::SYS_MMAP;
use rvisor_kernel_arch::x86_64::syscall::SYS_MMAP as SYS_MMAP_X86_64;
use rvisor_kernel_fs::{CHAR_DEV_ZERO, FileKind, MmapRequest};

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::require_vfs;
use crate::sys::_task::{over_as_limit, over_data_limit};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mmap";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MMAP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MMAP_X86_64 as usize);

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
    // Linux `do_mmap` checks `MAP_SHARED_VALIDATE` for files only; for anonymous memory
    // it is no map type.
    if flags & MAP_ANONYMOUS != 0 && flags & MAP_TYPE == MAP_SHARED_VALIDATE {
        return Errno::EINVAL.into();
    }
    let flags = tri!(map_flags(flags));
    if (flags & (MAP_FIXED | MAP_FIXED_NOREPLACE)) != 0 && !addr.is_multiple_of(page) {
        return Errno::EINVAL.into();
    }
    let Some(aligned_len) = len.checked_next_multiple_of(page) else {
        return Errno::ENOMEM.into();
    };
    // Linux `may_expand_vm`: enforce `RLIMIT_AS` on total virtual address space
    // (accounting for existing mappings replaced by `MAP_FIXED`).
    let total = ctx.mm.total_vm(ctx.address_space).unwrap_or(0);
    let replaced = if flags & MAP_FIXED != 0 && flags & MAP_FIXED_NOREPLACE == 0 {
        addr.checked_add(aligned_len)
            .and_then(|end| {
                ctx.mm
                    .mapped_bytes_in_range(ctx.address_space, addr, end)
                    .ok()
            })
            .unwrap_or(0)
    } else {
        0
    };
    if over_as_limit(
        ctx,
        total.saturating_sub(replaced).saturating_add(aligned_len),
    ) {
        return Errno::ENOMEM.into();
    }
    // Linux `may_expand_vm`: private writable mappings other than stacks are data.
    if prot & PROT_WRITE != 0 && flags & (MAP_SHARED | MAP_STACK) == 0 {
        let data = ctx.mm.data_vm(ctx.address_space).unwrap_or(0);
        if over_data_limit(ctx, data.saturating_add(aligned_len)) {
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
    let hint = if low && !fixed && addr == 0 {
        LOW_2G / 2
    } else {
        addr
    };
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
            let origin = vfs
                .vma_origin_for_fd(ctx.thread, fd_table, fd, shared, None)
                .ok()
                .flatten()
                .map(Arc::new);
            return ctx
                .mm
                .mmap_anonymous_abi_with_origin(
                    ctx.thread,
                    ctx.address_space,
                    addr,
                    len,
                    prot,
                    flags | MAP_ANONYMOUS,
                    origin,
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
                page_size: ctx.mm.layout().page_size,
            };
            let map = tri!(vfs.mmap_device(ctx.thread, fd_table, fd, &req));
            let origin = vfs
                .vma_origin_for_fd(ctx.thread, fd_table, fd, shared, map.path.as_deref())
                .ok()
                .flatten()
                .map(Arc::new);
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
                    origin,
                )
                .map_err(|e| e.to_errno())
                .into();
        }
        _ => return Errno::ENODEV.into(),
    }

    let Some(fc) = tri!(vfs.file_content_for_fd(ctx.thread, fd_table, fd)) else {
        return Errno::ENODEV.into();
    };
    let origin = vfs
        .vma_origin_for_fd(ctx.thread, fd_table, fd, shared, None)
        .ok()
        .flatten()
        .map(Arc::new);
    ctx.mm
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
            origin,
        )
        .map_err(|e| e.to_errno())
        .into()
}
