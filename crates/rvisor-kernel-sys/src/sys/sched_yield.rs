//! `sched_yield(2)` — a scheduling hint; returns immediately (each guest thread
//! runs on its own host thread, which the host scheduler preempts anyway).
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_YIELD as SYS_SCHED_YIELD_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_YIELD as SYS_SCHED_YIELD_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_yield";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SCHED_YIELD_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SCHED_YIELD_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    SyscallOutcome::Return(0)
}
