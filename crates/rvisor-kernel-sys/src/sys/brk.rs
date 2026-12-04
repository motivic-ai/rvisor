//! `brk(2)` — query or adjust the guest program break.
//!
//! Follows Linux failure semantics: invalid, reserved, overlapping, or OOM
//! requests return the unchanged current program break rather than `-ENOMEM`.

use rvisor_kernel_arch::arm64::syscall::SYS_BRK;
use rvisor_kernel_arch::x86_64::syscall::SYS_BRK as SYS_BRK_X86_64;

use crate::sys::_task::{over_as_limit, over_data_limit};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "brk";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_BRK as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_BRK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let new_brk = args.args[0];
    let cur = || ctx.mm.current_brk(ctx.address_space).unwrap_or(0);
    let cur_brk = cur();
    let page = ctx.mm.layout().page_size;
    // Linux `check_data_rlimit` + `may_expand_vm`: the heap above `start_brk` counts
    // against `RLIMIT_DATA`, and growing the heap counts against `RLIMIT_AS`.
    if let Ok(start) = ctx.mm.brk_start(ctx.address_space)
        && new_brk >= start
    {
        if over_data_limit(ctx, new_brk - start) {
            return SyscallOutcome::Return(cur_brk);
        }
        if new_brk > cur_brk {
            let old_end = cur_brk.max(start).next_multiple_of(page);
            let Some(new_end) = new_brk.checked_next_multiple_of(page) else {
                return SyscallOutcome::Return(cur_brk);
            };
            let delta = new_end.saturating_sub(old_end);
            if delta > 0 {
                let total = ctx.mm.total_vm(ctx.address_space).unwrap_or(0);
                if over_as_limit(ctx, total.saturating_add(delta)) {
                    return SyscallOutcome::Return(cur_brk);
                }
            }
        }
    }
    match ctx.mm.brk(ctx.thread, ctx.address_space, new_brk) {
        Ok(brk) => SyscallOutcome::Return(brk),
        Err(_) => SyscallOutcome::Return(cur()),
    }
}
