//! `msync(2)` — validate range/flags and synchronize a memory mapping.
//!
//! All VFS files in the sandbox are in-memory (`FileContent` extents shared
//! directly with `MAP_SHARED` mappings), so once the address alignment, flags,
//! and VMA coverage checks pass there is no separate page-cache writeback step.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_MSYNC as SYS_MSYNC_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MSYNC as SYS_MSYNC_X86_64;
use rvisor_kernel_mm::Madvise;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "msync";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MSYNC_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MSYNC_X86_64 as usize);

const MS_ASYNC: u32 = 1;
const MS_INVALIDATE: u32 = 2;
const MS_SYNC: u32 = 4;
const MS_VALID_MASK: u32 = MS_ASYNC | MS_INVALIDATE | MS_SYNC;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    let flags = args.args[2] as u32;

    if (flags & !MS_VALID_MASK) != 0 {
        return Errno::EINVAL.into();
    }
    if (flags & MS_ASYNC) != 0 && (flags & MS_SYNC) != 0 {
        return Errno::EINVAL.into();
    }

    let page = ctx.mm.layout().page_size;
    if !addr.is_multiple_of(page) {
        return Errno::EINVAL.into();
    }

    if len == 0 {
        return SyscallOutcome::Return(0);
    }

    let Some(aligned_len) = len.checked_next_multiple_of(page) else {
        return Errno::ENOMEM.into();
    };
    if addr.checked_add(aligned_len).is_none() {
        return Errno::ENOMEM.into();
    }

    if ctx
        .mm
        .madvise(ctx.thread, ctx.address_space, addr, len, Madvise::Check)
        .is_err()
    {
        return Errno::ENOMEM.into();
    }

    SyscallOutcome::Return(0)
}
