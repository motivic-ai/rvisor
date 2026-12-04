//! `madvise(2)` — `MADV_DONTNEED`/`MADV_FREE` drop pages; `MADV_DONTFORK`/`MADV_DOFORK`
//! toggle VMA fork inheritance; advisory hints validate the range.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_MADVISE as SYS_MADVISE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MADVISE as SYS_MADVISE_X86_64;
use rvisor_kernel_mm::{Madvise, MmError};

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "madvise";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MADVISE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MADVISE_X86_64 as usize);

const MADV_NORMAL: i32 = 0;
const MADV_RANDOM: i32 = 1;
const MADV_SEQUENTIAL: i32 = 2;
const MADV_WILLNEED: i32 = 3;
const MADV_DONTNEED: i32 = 4;
const MADV_FREE: i32 = 8;
const MADV_REMOVE: i32 = 9;
const MADV_DONTFORK: i32 = 10;
const MADV_DOFORK: i32 = 11;
const MADV_MERGEABLE: i32 = 12;
const MADV_UNMERGEABLE: i32 = 13;
const MADV_HUGEPAGE: i32 = 14;
const MADV_NOHUGEPAGE: i32 = 15;
const MADV_DONTDUMP: i32 = 16;
const MADV_DODUMP: i32 = 17;
const MADV_HWPOISON: i32 = 100;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    let op = match args.args[2] as i32 {
        MADV_DONTNEED => Madvise::DontNeed,
        MADV_FREE => Madvise::Free,
        MADV_DONTFORK => Madvise::DontFork,
        MADV_DOFORK => Madvise::DoFork,
        MADV_HUGEPAGE => Madvise::Hugepage,
        MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL | MADV_WILLNEED | MADV_MERGEABLE
        | MADV_UNMERGEABLE | MADV_NOHUGEPAGE | MADV_DONTDUMP | MADV_DODUMP => Madvise::Check,
        // Application-visible side effects we cannot honour yet.
        MADV_REMOVE => return Errno::ENOSYS.into(),
        MADV_HWPOISON => return Errno::EPERM.into(),
        _ => return Errno::EINVAL.into(),
    };
    let page = ctx.mm.layout().page_size;
    if !addr.is_multiple_of(page)
        || len
            .checked_next_multiple_of(page)
            .and_then(|l| addr.checked_add(l))
            .is_none()
    {
        return Errno::EINVAL.into();
    }
    match ctx.mm.madvise(ctx.thread, ctx.address_space, addr, len, op) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(MmError::RuleH2Violation) => Errno::ENOMEM.into(),
        Err(err) => err.to_errno().into(),
    }
}
