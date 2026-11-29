//! `mprotect(2)` — update guest page protections and guard the Rule H2 trampoline.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_MPROTECT;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mprotect";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MPROTECT as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(10);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    let Ok(prot) = u32::try_from(args.args[2]) else {
        return Errno::EINVAL.into();
    };
    match ctx
        .mm
        .mprotect_abi(ctx.thread, ctx.address_space, addr, len, prot)
    {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.to_errno().into(),
    }
}
