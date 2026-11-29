//! `kill(2)` — send a process-directed signal.
//!
//! `pid > 0` targets one process (a non-leader TID names its process), `0` the caller's process group, `-1` every
//! process except init and the caller, `< -1` process group `-pid`. Delivery to a
//! thread that does not block the signal is chosen by `TaskTables::queue_group_signal`.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_USER, SIGNAL_MAX};
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_table::Handle;

use crate::sys::_task::{KickTarget, kick_receivers, signal_sent, target_thread_group, user_siginfo};
use rvisor_kernel_arch::arm64::syscall::SYS_KILL as SYS_KILL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_KILL as SYS_KILL_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "kill";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_KILL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_KILL_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let signo = args.args[1] as i32;
    if !(0..=SIGNAL_MAX).contains(&signo) {
        return Errno::EINVAL.into();
    }
    let info = user_siginfo(ctx, signo, SI_USER);
    match pid {
        p if p > 0 => match target_thread_group(ctx, p) {
            Ok(_) if signo == 0 => SyscallOutcome::Return(0),
            Ok(tg) => {
                let sent = ctx.tasks.queue_group_signal(tg, signo, info, ctx.thread);
                kick_receivers(ctx, KickTarget::Group(tg));
                signal_sent(sent)
            }
            Err(err) => err.into(),
        },
        0 => {
            let Some((pgid, _)) = ctx.tasks.thread_group_pgid_sid(ctx.thread_group) else {
                return Errno::ESRCH.into();
            };
            kill_group(ctx, pgid, signo, info)
        }
        -1 => kill_all(ctx, signo, info),
        p => match p.checked_neg() {
            Some(pgid) => kill_group(ctx, pgid as u32, signo, info),
            None => Errno::ESRCH.into(),
        },
    }
}

fn kill_group(
    ctx: &SyscallCtx<'_>,
    pgid: u32,
    signo: i32,
    info: rvisor_kernel_abi::signal::SigInfo,
) -> SyscallOutcome {
    let sent = ctx.tasks.kill_process_group(pgid, signo, info, ctx.thread);
    kick_receivers(ctx, KickTarget::All);
    match sent {
        Ok(_) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}

fn kill_all(
    ctx: &SyscallCtx<'_>,
    signo: i32,
    info: rvisor_kernel_abi::signal::SigInfo,
) -> SyscallOutcome {
    let mut targets: Vec<Handle<ThreadGroup>> = Vec::new();
    for task in ctx.tasks.alive_tasks() {
        let Some(meta) = ctx.tasks.task_meta(ctx.thread, task) else {
            continue;
        };
        if meta.tgid != 1 && meta.thread_group != ctx.thread_group && !targets.contains(&meta.thread_group) {
            targets.push(meta.thread_group);
        }
    }
    if targets.is_empty() {
        return Errno::ESRCH.into();
    }
    if signo != 0 {
        for tg in targets {
            let _ = ctx.tasks.queue_group_signal(tg, signo, info, ctx.thread);
        }
        kick_receivers(ctx, KickTarget::All);
    }
    SyscallOutcome::Return(0)
}
