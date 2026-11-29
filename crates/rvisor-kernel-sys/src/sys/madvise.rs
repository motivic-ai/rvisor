//! `madvise(2)` — `MADV_DONTNEED`/`MADV_FREE` drop pages; hints are accepted as no-ops (gVisor parity).

use rvisor_kernel_arch::arm64::syscall::SYS_MADVISE as SYS_MADVISE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MADVISE as SYS_MADVISE_X86_64;
use rvisor_kernel_abi::errno::Errno;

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
    let advice = args.args[2] as i32;
    if !addr.is_multiple_of(ctx.mm.layout().page_size) {
        return Errno::EINVAL.into();
    }
    match advice {
        MADV_DONTNEED | MADV_FREE => {
            if len == 0 {
                return SyscallOutcome::Return(0);
            }
            match ctx
                .mm
                .madvise_dontneed(ctx.thread, ctx.address_space, addr, len)
            {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.to_errno().into(),
            }
        }
        MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL | MADV_WILLNEED | MADV_DONTFORK
        | MADV_DOFORK | MADV_MERGEABLE | MADV_UNMERGEABLE | MADV_HUGEPAGE | MADV_NOHUGEPAGE
        | MADV_DONTDUMP | MADV_DODUMP => SyscallOutcome::Return(0),
        // Application-visible side effects we cannot honour yet.
        MADV_REMOVE => Errno::ENOSYS.into(),
        MADV_HWPOISON => Errno::EPERM.into(),
        _ => Errno::EINVAL.into(),
    }
}
