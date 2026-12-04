//! `getpriority(2)` — return process/pgrp/user scheduling priority as `20 - nice` (`1..=40`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETPRIORITY as SYS_GETPRIORITY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETPRIORITY as SYS_GETPRIORITY_X86_64;

use crate::sys::_task::target_thread_group;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getpriority";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETPRIORITY_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETPRIORITY_X86_64 as usize);

const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let which = args.args[0] as i32;
    let who = args.args[1] as i32;
    if who < 0 {
        return Errno::ESRCH.into();
    }
    let res = match which {
        PRIO_PROCESS => target_thread_group(ctx, who).and_then(|tg| ctx.tasks.nice(tg)),
        PRIO_PGRP => {
            let pgid = if who == 0 {
                ctx.tasks
                    .thread_group_pgid_sid(ctx.thread_group)
                    .map_or(0, |(p, _)| p)
            } else {
                who as u32
            };
            let my_pgid = ctx
                .tasks
                .thread_group_pgid_sid(ctx.thread_group)
                .map_or(0, |(p, _)| p);
            if pgid == my_pgid {
                ctx.tasks.nice(ctx.thread_group)
            } else if let Some(tg) = ctx.tasks.find_thread_group_by_pid(pgid) {
                ctx.tasks.nice(tg)
            } else {
                Err(Errno::ESRCH)
            }
        }
        PRIO_USER => {
            let target_uid = if who == 0 {
                ctx.tasks.task_credentials(ctx.owner).ruid
            } else {
                who as u32
            };
            let mut best_nice: Option<i32> = None;
            ctx.tasks.thread_groups_table().for_each_live(|tg| {
                if ctx.tasks.thread_group_is_zombie(tg) == Some(true) {
                    return;
                }
                let Some(tasks) = ctx.tasks.thread_group_tasks(tg) else {
                    return;
                };
                let matches_uid = tasks.into_iter().any(|task| {
                    ctx.tasks
                        .task_credentials_by_handle(ctx.thread, task)
                        .is_some_and(|c| c.ruid == target_uid)
                });
                if matches_uid && let Ok(nice) = ctx.tasks.nice(tg) {
                    best_nice = Some(best_nice.map_or(nice, |b| b.min(nice)));
                }
            });
            best_nice.ok_or(Errno::ESRCH)
        }
        _ => Err(Errno::EINVAL),
    };
    match res {
        Ok(nice) => SyscallOutcome::Return((20 - nice) as u64),
        Err(e) => e.into(),
    }
}
