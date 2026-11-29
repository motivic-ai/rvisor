//! `pselect6(2)` — `select` with a `timespec` timeout and an atomically installed signal mask.

use rvisor_kernel_arch::arm64::syscall::SYS_PSELECT6 as SYS_PSELECT6_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PSELECT6 as SYS_PSELECT6_X86_64;

use crate::sys::_sock::{SelectTimeout, clear_matching_restart_record, select_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pselect6";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PSELECT6_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PSELECT6_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [nfds, r, w, x, tmo, sig] = args.args;
    let sigmask = if sig == 0 {
        None
    } else {
        let mut raw = [0u8; 16];
        if let Err(err) = ctx.copy_in(sig, &mut raw) {
            let pc = ctx.tasks.general_regs(ctx.owner).pc;
            clear_matching_restart_record(ctx, pc);
            return err.into();
        }
        let word = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
        Some((word(0), word(1)))
    };
    select_impl(ctx, nfds, [r, w, x], tmo, SelectTimeout::Nanos, sigmask)
}
