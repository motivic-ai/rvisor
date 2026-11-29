//! `sigaltstack(2)` — query and/or configure the calling task's alternate signal stack.

use rvisor_kernel_arch::arm64::syscall::SYS_SIGALTSTACK as SYS_SIGALTSTACK_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SIGALTSTACK as SYS_SIGALTSTACK_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sigaltstack";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SIGALTSTACK_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SIGALTSTACK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let ss_ptr = args.args[0];
    let old_ss_ptr = args.args[1];
    let current_sp = ctx.tasks.general_regs(ctx.owner).sp;

    let new_ss = if ss_ptr != 0 {
        match ctx.read_sigaltstack(ss_ptr) {
            Ok(ss) => Some(ss),
            Err(err) => return err.into(),
        }
    } else {
        None
    };

    // Snapshot raw altstack state so a faulting `old_ss_ptr` copy-out leaves
    // the task's alternate signal stack unchanged.
    let saved_raw = ctx.tasks.private_state(ctx.owner).signal_stack();

    let old_ss = match ctx.tasks.sigaltstack(ctx.owner, new_ss, current_sp) {
        Ok(old) => old,
        Err(err) => return err.into(),
    };

    if old_ss_ptr != 0
        && let Err(err) = ctx.write_sigaltstack(old_ss_ptr, old_ss)
    {
        if new_ss.is_some() {
            let st = ctx.tasks.private_state_mut(ctx.owner);
            st.sigaltstack_sp = saved_raw.sp;
            st.sigaltstack_size = saved_raw.size;
            st.sigaltstack_flags = saved_raw.flags;
        }
        return err.into();
    }

    SyscallOutcome::Return(0)
}
