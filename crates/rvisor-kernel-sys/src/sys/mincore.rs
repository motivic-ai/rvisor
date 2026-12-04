//! `mincore(2)` — every mapped page is reported resident (`ENOMEM` for a hole).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_MINCORE as SYS_MINCORE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MINCORE as SYS_MINCORE_X86_64;
use rvisor_kernel_mm::Madvise;

use crate::sys::_fs::tri;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mincore";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MINCORE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MINCORE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (addr, len, vec) = (args.args[0], args.args[1], args.args[2]);
    let page = ctx.mm.layout().page_size;
    if !addr.is_multiple_of(page) {
        return Errno::EINVAL.into();
    }
    let Some(end) = len
        .checked_next_multiple_of(page)
        .and_then(|l| addr.checked_add(l))
    else {
        return Errno::ENOMEM.into();
    };
    if ctx
        .mm
        .madvise(ctx.thread, ctx.address_space, addr, len, Madvise::Check)
        .is_err()
    {
        return Errno::ENOMEM.into();
    }
    let resident = [1u8; 4096];
    let mut pages = ((end - addr) / page) as usize;
    let mut out = vec;
    while pages > 0 {
        let n = pages.min(resident.len());
        tri!(ctx.copy_out(out, &resident[..n]));
        out += n as u64;
        pages -= n;
    }
    SyscallOutcome::Return(0)
}
