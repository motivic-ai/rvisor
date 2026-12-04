//! `mprotect(2)` — update guest page protections and guard the Rule H2 trampoline.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_MPROTECT;
use rvisor_kernel_arch::x86_64::syscall::SYS_MPROTECT as SYS_MPROTECT_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mprotect";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MPROTECT as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MPROTECT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    let Ok(prot) = u32::try_from(args.args[2]) else {
        return Errno::EINVAL.into();
    };
    // Linux `do_mprotect_pkey`: a length whose page-aligned end wraps is ENOMEM.
    let page = ctx.mm.layout().page_size;
    let wraps = len
        .checked_next_multiple_of(page)
        .and_then(|l| addr.checked_add(l))
        .is_none_or(|end| end <= addr);
    if len != 0 && addr.is_multiple_of(page) && wraps {
        return Errno::ENOMEM.into();
    }
    match ctx
        .mm
        .mprotect_abi(ctx.thread, ctx.address_space, addr, len, prot)
    {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.to_errno().into(),
    }
}
