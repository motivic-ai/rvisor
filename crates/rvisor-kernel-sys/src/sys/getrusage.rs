//! `getrusage(2)` — fill a 144-byte `struct rusage` with the caller's thread,
//! process or reaped-children CPU time; the other counters are zero.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETRUSAGE as SYS_GETRUSAGE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETRUSAGE as SYS_GETRUSAGE_X86_64;
use rvisor_kernel_task::CpuTimes;

use crate::sys::_task::timeval_bytes;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getrusage";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETRUSAGE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETRUSAGE_X86_64 as usize);

pub const RUSAGE_SIZE: usize = 144;
const RUSAGE_SELF: i32 = 0;
const RUSAGE_CHILDREN: i32 = -1;
const RUSAGE_THREAD: i32 = 1;

/// A `struct rusage` carrying only `ru_utime` and `ru_stime`.
pub(crate) fn rusage_bytes(t: CpuTimes) -> [u8; RUSAGE_SIZE] {
    let mut buf = [0u8; RUSAGE_SIZE];
    buf[0..16].copy_from_slice(&timeval_bytes(t.user_ns));
    buf[16..32].copy_from_slice(&timeval_bytes(t.system_ns()));
    buf
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let t = match args.args[0] as i32 {
        RUSAGE_SELF => ctx.tasks.group_cpu_times(ctx.thread_group),
        RUSAGE_CHILDREN => ctx.tasks.children_cpu_times(ctx.thread_group),
        RUSAGE_THREAD => ctx.tasks.task_cpu_times(ctx.owner.handle()),
        _ => return Errno::EINVAL.into(),
    };
    match ctx.copy_out(args.args[1], &rusage_bytes(t)) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
