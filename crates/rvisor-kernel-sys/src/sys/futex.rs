//! `futex(2)` — interim `FUTEX_WAIT` / `FUTEX_WAKE` only (replaced by the full
//! implementation from the kernel-sys-misc package).
//!
//! The word is read before the bucket lock (a guest copy may not run under
//! `FutexBucket`), so a wake racing that read could be missed; waits are capped
//! at 5 ms and report a spurious wakeup, which every futex caller tolerates.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_FUTEX as SYS_FUTEX_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FUTEX as SYS_FUTEX_X86_64;
use rvisor_kernel_task::{
    ClockId, Deadline, FUTEX_CMD_MASK, FUTEX_WAIT, FUTEX_WAKE, FutexError, FutexKey, FutexMemError,
    GuestFutexMemory,
};

use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "futex";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FUTEX_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FUTEX_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [uaddr, op, val, _, _, _] = args.args;
    let key = FutexKey::Private {
        address_space: ctx.address_space,
        uaddr,
    };
    let tasks = ctx.tasks;
    match op as u32 & FUTEX_CMD_MASK {
        FUTEX_WAIT => {
            let word = match ctx.read_u32(uaddr) {
                Ok(w) => w,
                Err(e) => return e.into(),
            };
            let deadline = Deadline::new(
                ClockId::Monotonic,
                tasks.now_nanos(ClockId::Monotonic) + 5_000_000,
            );
            match tasks.futex_table().futex_wait(
                tasks,
                ctx.owner,
                key,
                val as u32,
                Some(deadline),
                &Word(word),
                ctx.thread,
            ) {
                Ok(()) | Err(FutexError::Errno(Errno::ETIMEDOUT)) => SyscallOutcome::Return(0),
                Err(FutexError::InterruptedForStop) => RestartKind::StopTheWorld.into(),
                Err(FutexError::WouldFault(_)) => Errno::EAGAIN.into(),
                Err(FutexError::Errno(e)) => e.into(),
            }
        }
        FUTEX_WAKE => match tasks.futex_table().futex_wake(tasks, key, val as u32) {
            Ok(n) => SyscallOutcome::Return(u64::from(n)),
            Err(e) => e.to_errno().into(),
        },
        _ => Errno::ENOSYS.into(),
    }
}

struct Word(u32);

impl GuestFutexMemory for Word {
    fn load_u32_nonfaulting(&self, _uaddr: u64) -> Result<u32, FutexMemError> {
        Ok(self.0)
    }

    fn cmpxchg_u32_nonfaulting(&self, _: u64, _: u32, _: u32) -> Result<Result<u32, u32>, FutexMemError> {
        Err(FutexMemError::Fault)
    }
}
