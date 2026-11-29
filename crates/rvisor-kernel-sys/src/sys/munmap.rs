//! `munmap(2)` — unmap a guest virtual address range enforcing Rule H2 and alignment.

use rvisor_kernel_arch::arm64::syscall::SYS_MUNMAP;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "munmap";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MUNMAP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(11);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    match ctx.mm.munmap(ctx.thread, ctx.address_space, addr, len) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.to_errno().into(),
    }
}
