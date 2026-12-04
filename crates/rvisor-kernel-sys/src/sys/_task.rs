//! Shared helpers for the futex, signal, identity, resource and system-query syscalls.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigInfo;
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{
    RLIM_INFINITY, RLIMIT_AS, RLIMIT_DATA, RLIMIT_NOFILE, RLimit, WaitKind, WaitResult,
};

use crate::signal::restart_record_matches;
use crate::sys::_sock::arm_stw_deadline_restart;
use crate::{RestartKind, SyscallCtx, SyscallOutcome};

/// CPUs visible to the guest (`sched_getaffinity`, `sysinfo`, `getcpu`); matches
/// the `ProcFsConfig` default until the warden plumbs a configured count.
pub(crate) const SANDBOX_NR_CPUS: u32 = 1;

/// Bitmask of online CPUs for `nr_cpus` (`1..=64`).
pub(crate) const fn online_cpu_mask(nr_cpus: u32) -> u64 {
    if nr_cpus >= 64 {
        u64::MAX
    } else if nr_cpus == 0 {
        0
    } else {
        (1u64 << nr_cpus) - 1
    }
}

/// Guest memory reported by `sysinfo`; matches the `ProcFsConfig` default.
pub(crate) const SANDBOX_TOTAL_RAM: u64 = 512 * 1024 * 1024;

// Syscall numbers missing from `rvisor-kernel-arch`.
pub(crate) const ARM64_SYS_CAPGET: usize = 90;
pub(crate) const ARM64_SYS_CAPSET: usize = 91;
pub(crate) const ARM64_SYS_GETITIMER: usize = 102;
pub(crate) const ARM64_SYS_SETITIMER: usize = 103;
pub(crate) const ARM64_SYS_SCHED_GETSCHEDULER: usize = 120;
pub(crate) const ARM64_SYS_SCHED_GETPARAM: usize = 121;
pub(crate) const X86_64_SYS_GETITIMER: usize = 36;
pub(crate) const X86_64_SYS_SETITIMER: usize = 38;
pub(crate) const X86_64_SYS_CAPGET: usize = 125;
pub(crate) const X86_64_SYS_CAPSET: usize = 126;
pub(crate) const X86_64_SYS_SCHED_GETPARAM: usize = 143;
pub(crate) const X86_64_SYS_SCHED_GETSCHEDULER: usize = 145;

/// `USER_HZ`, the unit of `clock_t` in `times(2)`.
pub(crate) const USER_HZ: u64 = 100;

/// Caller's thread-group ID (`getpid`).
pub(crate) fn self_tgid(ctx: &SyscallCtx<'_>) -> u32 {
    ctx.tasks
        .task_meta(ctx.thread, ctx.owner.handle())
        .map_or(0, |m| m.tgid)
}

/// Caller's thread ID (`gettid`).
pub(crate) fn self_tid(ctx: &SyscallCtx<'_>) -> u32 {
    ctx.tasks
        .task_meta(ctx.thread, ctx.owner.handle())
        .map_or(0, |m| m.tid)
}

/// Resolve `pid` (`0` = caller) to a live thread group. As on Linux, the TID of
/// a non-leader thread names that thread's process.
pub(crate) fn target_thread_group(
    ctx: &SyscallCtx<'_>,
    pid: i32,
) -> Result<Handle<ThreadGroup>, Errno> {
    match pid {
        0 => Ok(ctx.thread_group),
        p if p < 0 => Err(Errno::ESRCH),
        p => ctx
            .tasks
            .find_thread_group_by_pid(p as u32)
            .or_else(|| {
                let task = ctx.tasks.find_task_by_tid(p as u32)?;
                Some(ctx.tasks.task_meta(ctx.thread, task)?.thread_group)
            })
            .ok_or(Errno::ESRCH),
    }
}

/// `siginfo_t` for a user-sent signal: `si_pid` = caller tgid, `si_uid` = 0 (`_sifields._kill`).
pub(crate) fn user_siginfo(ctx: &SyscallCtx<'_>, signo: i32, code: i32) -> SigInfo {
    let mut info = SigInfo {
        signo,
        code,
        ..SigInfo::default()
    };
    info.fields[0..4].copy_from_slice(&self_tgid(ctx).to_le_bytes());
    info
}

/// Read a 128-byte `siginfo_t` from guest memory.
pub(crate) fn read_siginfo(ctx: &SyscallCtx<'_>, ptr: u64) -> Result<SigInfo, Errno> {
    let mut buf = [0u8; SigInfo::SIZE];
    ctx.copy_in(ptr, &mut buf)?;
    let mut info = SigInfo {
        signo: i32::from_le_bytes(buf[0..4].try_into().unwrap()),
        errno: i32::from_le_bytes(buf[4..8].try_into().unwrap()),
        code: i32::from_le_bytes(buf[8..12].try_into().unwrap()),
        ..SigInfo::default()
    };
    info.fields.copy_from_slice(&buf[16..]);
    Ok(info)
}

/// Write a 128-byte `siginfo_t` to guest memory.
pub(crate) fn write_siginfo(ctx: &SyscallCtx<'_>, ptr: u64, info: &SigInfo) -> Result<(), Errno> {
    let mut buf = [0u8; SigInfo::SIZE];
    buf[0..4].copy_from_slice(&info.signo.to_le_bytes());
    buf[4..8].copy_from_slice(&info.errno.to_le_bytes());
    buf[8..12].copy_from_slice(&info.code.to_le_bytes());
    buf[16..].copy_from_slice(&info.fields);
    ctx.copy_out(ptr, &buf)
}

/// Encode a 16-byte `struct timeval` from nanoseconds.
pub(crate) fn timeval_bytes(nanos: u64) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&(nanos / 1_000_000_000).to_le_bytes());
    buf[8..16].copy_from_slice(&((nanos % 1_000_000_000) / 1_000).to_le_bytes());
    buf
}

/// Which vCPUs to kick after queueing a signal.
pub(crate) enum KickTarget {
    Group(Handle<ThreadGroup>),
    Thread(u32),
    All,
}

/// Kick the receiving vCPUs so a task running guest code sees a signal just
/// queued (a task blocked in a wait is woken by the queue itself).
pub(crate) fn kick_receivers(ctx: &SyscallCtx<'_>, target: KickTarget) {
    let Some(k) = ctx.kernel else {
        return;
    };
    match target {
        KickTarget::Group(tg) => k.vcpus().kick_thread_group(ctx.tasks, tg),
        KickTarget::Thread(tid) => {
            if let Some(task) = ctx.tasks.find_task_by_tid(tid) {
                k.vcpus().kick_task(task);
            }
        }
        KickTarget::All => k.vcpus().kick_all(),
    }
}

/// Map a signal-queueing result to the syscall return (`0` whether queued or coalesced).
pub(crate) fn signal_sent(res: Result<bool, Errno>) -> SyscallOutcome {
    match res {
        Ok(_) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}

/// Read a 16-byte `struct rlimit` / `struct rlimit64` from guest memory.
pub(crate) fn read_rlimit(ctx: &SyscallCtx<'_>, ptr: u64) -> Result<RLimit, Errno> {
    let mut buf = [0u8; 16];
    ctx.copy_in(ptr, &mut buf)?;
    Ok(RLimit {
        cur: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
        max: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
    })
}

/// Write a 16-byte `struct rlimit` / `struct rlimit64` to guest memory.
pub(crate) fn write_rlimit(ctx: &SyscallCtx<'_>, ptr: u64, lim: RLimit) -> Result<(), Errno> {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&lim.cur.to_le_bytes());
    buf[8..16].copy_from_slice(&lim.max.to_le_bytes());
    ctx.copy_out(ptr, &buf)
}

/// Shared `prlimit64` / `getrlimit` / `setrlimit`: read the old limit and, if
/// `new` is set, replace it. A new `RLIMIT_NOFILE` soft limit on the caller's
/// own process is pushed into its `FdTable`.
pub(crate) fn do_prlimit(
    ctx: &SyscallCtx<'_>,
    tg: Handle<ThreadGroup>,
    resource: u32,
    new: Option<RLimit>,
) -> Result<RLimit, Errno> {
    let Some(new) = new else {
        return ctx.tasks.rlimit(tg, resource);
    };
    let nr_open = ctx
        .vfs
        .map_or(rvisor_kernel_task::NR_OPEN_MAX, |v| v.nr_open());
    let old = ctx
        .tasks
        .set_rlimit_with_nr_open(tg, resource, new, nr_open)?;
    if resource == RLIMIT_NOFILE
        && tg == ctx.thread_group
        && let Some(fd_table) = ctx.fd_table
    {
        let cur = new.cur.clamp(1, u64::from(rvisor_kernel_fs::MAX_FD_LIMIT)) as u32;
        let _ = fd_table.set_nofile_limit(cur);
    }
    if let Some(vfs) = ctx.vfs
        && let Some(meta) = ctx.tasks.thread_group_meta(ctx.thread, tg)
        && let Ok(all) = ctx.tasks.all_rlimits(tg)
    {
        vfs.proc_processes()
            .set_limits(meta.tgid, rvisor_kernel_fs::ProcLimits::from_rlimits(&all));
    }
    Ok(old)
}

/// Whether growing the data mappings to `bytes` would pass the caller's finite
/// `RLIMIT_DATA` soft limit (Linux `may_expand_vm` / `check_data_rlimit`).
pub(crate) fn over_data_limit(ctx: &SyscallCtx<'_>, bytes: u64) -> bool {
    ctx.tasks
        .rlimit(ctx.thread_group, RLIMIT_DATA)
        .is_ok_and(|l| l.cur != RLIM_INFINITY && bytes > l.cur)
}

/// Whether growing total virtual address space mappings to `bytes` would pass
/// the caller's finite `RLIMIT_AS` soft limit (Linux `may_expand_vm`).
pub(crate) fn over_as_limit(ctx: &SyscallCtx<'_>, bytes: u64) -> bool {
    ctx.tasks
        .rlimit(ctx.thread_group, RLIMIT_AS)
        .is_ok_and(|l| l.cur != RLIM_INFINITY && bytes > l.cur)
}

/// Block interruptibly until a signal is deliverable (`rt_sigsuspend`, `pause`).
///
/// Returns `ERESTARTNOHAND` semantics on a signal (handler -> `-EINTR`, ignored
/// or stop -> restart) and a transparent restart on stop-the-world. Persists
/// `arg0` (a decoded argument, for example the `rt_sigsuspend` mask) in the
/// `RestartRecord` so a stop-the-world restart never re-reads guest memory.
pub(crate) fn block_until_signal(
    ctx: &mut SyscallCtx<'_>,
    current_pc: u64,
    arg0: u64,
) -> SyscallOutcome {
    let task = ctx.owner.handle();
    loop {
        let ticket = ctx.tasks.prepare_wait(task);
        match ctx.tasks.wait_with_ticket(
            ctx.owner,
            ctx.thread,
            ticket,
            WaitKind::Interruptible,
            None,
        ) {
            WaitResult::Woken | WaitResult::TimedOut => continue,
            WaitResult::InterruptedBySignal => {
                return SyscallOutcome::Restart(RestartKind::NoHand);
            }
            WaitResult::InterruptedByStop => {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
                arm_stw_deadline_restart(ctx, current_pc, None);
                ctx.tasks.restart_record_mut(ctx.owner).args[0] = arg0;
                return SyscallOutcome::Restart(RestartKind::StopTheWorld);
            }
        }
    }
}

/// If this call re-enters after a stop-the-world unwind at the same call site,
/// return the decoded `arg0` that [`block_until_signal`] persisted.
pub(crate) fn resumed_stw_arg0(ctx: &SyscallCtx<'_>, current_pc: u64) -> Option<u64> {
    let rec = ctx.tasks.restart_record(ctx.owner);
    (restart_record_matches(rec, ctx.syscall_nr, current_pc)
        && rec.kind() == rvisor_kernel_task::RestartKind::StopTheWorld)
        .then_some(rec.args[0])
}
