//! `brk(2)` — query or adjust the guest program break.
//!
//! Follows Linux failure semantics: invalid, reserved, overlapping, or OOM
//! requests return the unchanged current program break rather than `-ENOMEM`.

use rvisor_kernel_arch::arm64::syscall::SYS_BRK;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "brk";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_BRK as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(12);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let new_brk = args.args[0];
    match ctx.mm.brk(ctx.thread, ctx.address_space, new_brk) {
        Ok(brk) => SyscallOutcome::Return(brk),
        Err(_) => {
            let cur = ctx.mm.current_brk(ctx.address_space).unwrap_or(0);
            SyscallOutcome::Return(cur)
        }
    }
}
