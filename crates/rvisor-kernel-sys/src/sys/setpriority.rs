//! `setpriority(2)` — set process/pgrp/user scheduling nice value (`-20..=19`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETPRIORITY as SYS_SETPRIORITY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETPRIORITY as SYS_SETPRIORITY_X86_64;
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::CAP_SYS_NICE;

use crate::sys::_task::target_thread_group;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setpriority";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETPRIORITY_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETPRIORITY_X86_64 as usize);

const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;

/// Linux `set_one_prio`: check permission (`CAP_SYS_NICE`, self, or matching `ruid`/`euid`)
/// before applying `set_nice` (which enforces `EACCES` when raising priority without `CAP_SYS_NICE`).
fn set_one_prio(
    ctx: &SyscallCtx<'_>,
    tg: Handle<ThreadGroup>,
    prio: i32,
    can_raise: bool,
    caller_euid: u32,
) -> Result<(), Errno> {
    let permitted = can_raise
        || tg == ctx.thread_group
        || ctx.tasks.thread_group_tasks(tg).is_some_and(|tasks| {
            tasks.into_iter().any(|task| {
                ctx.tasks
                    .task_credentials_by_handle(ctx.thread, task)
                    .is_some_and(|c| c.ruid == caller_euid || c.euid == caller_euid)
            })
        });
    if !permitted {
        return Err(Errno::EPERM);
    }
    ctx.tasks.set_nice(tg, prio, can_raise)
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let which = args.args[0] as i32;
    let who = args.args[1] as i32;
    let prio = args.args[2] as i32;
    if who < 0 {
        return Errno::ESRCH.into();
    }
    let can_raise = ctx
        .tasks
        .caps(ctx.owner.handle())
        .has_effective(CAP_SYS_NICE);
    let caller_creds = ctx.tasks.task_credentials(ctx.owner);
    let res = match which {
        PRIO_PROCESS => target_thread_group(ctx, who)
            .and_then(|tg| set_one_prio(ctx, tg, prio, can_raise, caller_creds.euid))
            .map(|()| 0),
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
                set_one_prio(ctx, ctx.thread_group, prio, can_raise, caller_creds.euid).map(|()| 0)
            } else if let Some(tg) = ctx.tasks.find_thread_group_by_pid(pgid) {
                set_one_prio(ctx, tg, prio, can_raise, caller_creds.euid).map(|()| 0)
            } else {
                Err(Errno::ESRCH)
            }
        }
        PRIO_USER => {
            let target_uid = if who == 0 {
                caller_creds.ruid
            } else {
                who as u32
            };
            let mut matched = Vec::new();
            ctx.tasks.thread_groups_table().for_each_live(|tg| {
                if ctx.tasks.thread_group_is_zombie(tg) == Some(true) {
                    return;
                }
                let Some(tasks) = ctx.tasks.thread_group_tasks(tg) else {
                    return;
                };
                if tasks.into_iter().any(|task| {
                    ctx.tasks
                        .task_credentials_by_handle(ctx.thread, task)
                        .is_some_and(|c| c.ruid == target_uid)
                }) {
                    matched.push(tg);
                }
            });
            let mut result: Result<u64, Errno> = Err(Errno::ESRCH);
            for tg in matched {
                match set_one_prio(ctx, tg, prio, can_raise, caller_creds.euid) {
                    Ok(()) => {
                        if result == Err(Errno::ESRCH) {
                            result = Ok(0);
                        }
                    }
                    Err(err) => result = Err(err),
                }
            }
            result
        }
        _ => Err(Errno::EINVAL),
    };
    res.into()
}
