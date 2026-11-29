//! `wait4(2)` — wait for a child process to change state.

use rvisor_kernel_arch::arm64::syscall::SYS_WAIT4 as SYS_WAIT4_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_WAIT4 as SYS_WAIT4_X86_64;

use crate::process::wait_child;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "wait4";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_WAIT4_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_WAIT4_X86_64 as usize);

/// `sizeof(struct rusage)` on 64-bit Linux.
const RUSAGE_SIZE: usize = 144;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [pid, wstatus_ptr, options, rusage_ptr, _, _] = args.args;
    let found = match wait_child(ctx, pid as i32, options as u32) {
        Ok(f) => f,
        Err(outcome) => return outcome,
    };
    let Some(child) = found else {
        return SyscallOutcome::Return(0);
    };
    if wstatus_ptr != 0
        && let Err(e) = ctx.write_i32(wstatus_ptr, child.wstatus)
    {
        return e.into();
    }
    if rusage_ptr != 0
        && let Err(e) = ctx.copy_out(rusage_ptr, &[0u8; RUSAGE_SIZE])
    {
        return e.into();
    }
    SyscallOutcome::Return(u64::from(child.pid))
}
