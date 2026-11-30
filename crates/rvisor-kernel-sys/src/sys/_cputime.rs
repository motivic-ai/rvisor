//! CPU-time clock ids (`CLOCK_PROCESS_CPUTIME_ID`, `CLOCK_THREAD_CPUTIME_ID` and the
//! dynamic ids of `clock_getcpuclockid` / `pthread_getcpuclockid`), shared by
//! `clock_gettime`, `clock_getres` and `clock_nanosleep`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::time::{CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::Handle;

use crate::SyscallCtx;
use crate::sys::_task::self_tid;

const CPUCLOCK_PROF: i32 = 0;
const CPUCLOCK_VIRT: i32 = 1;
const CPUCLOCK_SCHED: i32 = 2;
const CPUCLOCK_PERTHREAD: i32 = 4;
const CPUCLOCK_WHICH_MASK: i32 = 3;

/// Resolution of the tick-sampled `PROF`/`VIRT` clocks (`1 / HZ`, HZ = 250).
const TICK_NANOS: i64 = 4_000_000;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum CpuClockTarget {
    Thread(Handle<Task>),
    Process(Handle<ThreadGroup>),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct CpuClock {
    pub target: CpuClockTarget,
    which: i32,
}

impl CpuClock {
    /// `Some` for a CPU-time clock id (`Err(EINVAL)` if it names no task), `None` otherwise.
    pub(crate) fn decode(
        ctx: &SyscallCtx<'_>,
        raw: i32,
        gettime: bool,
    ) -> Option<Result<Self, Errno>> {
        let me = ctx.owner.handle();
        let (target, which) = match raw {
            CLOCK_PROCESS_CPUTIME_ID => (CpuClockTarget::Process(ctx.thread_group), CPUCLOCK_SCHED),
            CLOCK_THREAD_CPUTIME_ID => (CpuClockTarget::Thread(me), CPUCLOCK_SCHED),
            r if r < 0 => match dynamic_target(ctx, r, gettime) {
                Ok(t) => (t, r & CPUCLOCK_WHICH_MASK),
                Err(e) => return Some(Err(e)),
            },
            _ => return None,
        };
        Some(Ok(Self { target, which }))
    }

    /// Whether this is the calling thread's own thread clock.
    pub(crate) fn is_own_thread(&self, ctx: &SyscallCtx<'_>) -> bool {
        self.target == CpuClockTarget::Thread(ctx.owner.handle())
    }

    pub(crate) fn now_nanos(&self, ctx: &SyscallCtx<'_>) -> u64 {
        let t = match self.target {
            CpuClockTarget::Thread(task) => ctx.tasks.task_cpu_times(task),
            CpuClockTarget::Process(tg) => ctx.tasks.group_cpu_times(tg),
        };
        match self.which {
            CPUCLOCK_VIRT => t.user_ns,
            _ => t.total_ns,
        }
    }

    pub(crate) fn resolution_nanos(&self) -> i64 {
        if self.which == CPUCLOCK_SCHED {
            1
        } else {
            TICK_NANOS
        }
    }
}

/// Linux `pid_for_clock`: `~(id >> 3)` is the pid (`0` = caller), bit 2 marks a thread clock.
fn dynamic_target(ctx: &SyscallCtx<'_>, raw: i32, gettime: bool) -> Result<CpuClockTarget, Errno> {
    let which = raw & CPUCLOCK_WHICH_MASK;
    if !matches!(which, CPUCLOCK_PROF | CPUCLOCK_VIRT | CPUCLOCK_SCHED) {
        return Err(Errno::EINVAL);
    }
    let pid = !(raw >> 3);
    let thread = raw & CPUCLOCK_PERTHREAD != 0;
    if pid == 0 {
        return Ok(if thread {
            CpuClockTarget::Thread(ctx.owner.handle())
        } else {
            CpuClockTarget::Process(ctx.thread_group)
        });
    }
    let pid = u32::try_from(pid).map_err(|_| Errno::EINVAL)?;
    if thread {
        let task = ctx.tasks.find_task_by_tid(pid).ok_or(Errno::EINVAL)?;
        let same_group = ctx
            .tasks
            .task_meta(ctx.thread, task)
            .is_some_and(|m| m.thread_group == ctx.thread_group);
        return if same_group {
            Ok(CpuClockTarget::Thread(task))
        } else {
            Err(Errno::EINVAL)
        };
    }
    if gettime && pid == self_tid(ctx) {
        return Ok(CpuClockTarget::Process(ctx.thread_group));
    }
    ctx.tasks
        .find_thread_group_by_pid(pid)
        .map(CpuClockTarget::Process)
        .ok_or(Errno::EINVAL)
}
