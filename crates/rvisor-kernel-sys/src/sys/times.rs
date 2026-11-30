//! `times(2)` — return clock ticks (`USER_HZ`) since boot and fill a 32-byte
//! `struct tms` with the process's and its reaped children's CPU time. A null
//! buffer is allowed.
use rvisor_kernel_task::ClockId;

use crate::sys::_task::USER_HZ;
use rvisor_kernel_arch::arm64::syscall::SYS_TIMES as SYS_TIMES_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_TIMES as SYS_TIMES_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "times";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_TIMES_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_TIMES_X86_64 as usize);

pub const TMS_SIZE: usize = 32;

const NANOS_PER_TICK: u64 = 1_000_000_000 / USER_HZ;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if args.args[0] != 0 {
        let me = ctx.tasks.group_cpu_times(ctx.thread_group);
        let kids = ctx.tasks.children_cpu_times(ctx.thread_group);
        let mut tms = [0u8; TMS_SIZE];
        for (i, ns) in [me.user_ns, me.system_ns(), kids.user_ns, kids.system_ns()]
            .into_iter()
            .enumerate()
        {
            tms[i * 8..i * 8 + 8].copy_from_slice(&(ns / NANOS_PER_TICK).to_le_bytes());
        }
        if let Err(err) = ctx.copy_out(args.args[0], &tms) {
            return err.into();
        }
    }
    SyscallOutcome::Return(ctx.tasks.now_nanos(ClockId::Monotonic) / NANOS_PER_TICK)
}
