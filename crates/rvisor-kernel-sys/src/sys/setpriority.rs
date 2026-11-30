//! `setpriority(2)` — set process/pgrp/user scheduling nice value (`-20..=19`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_task::CAP_SYS_NICE;

use crate::sys::_task::target_thread_group;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setpriority";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(140);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(141);

const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let which = args.args[0] as i32;
    let who = args.args[1] as i32;
    let prio = args.args[2] as i32;
    if who < 0 {
        return Errno::ESRCH.into();
    }
    let can_raise = ctx.tasks.caps(ctx.owner.handle()).has_effective(CAP_SYS_NICE);
    let res = match which {
        PRIO_PROCESS => target_thread_group(ctx, who)
            .and_then(|tg| ctx.tasks.set_nice(tg, prio, can_raise))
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
                ctx.tasks
                    .set_nice(ctx.thread_group, prio, can_raise)
                    .map(|()| 0)
            } else if let Some(tg) = ctx.tasks.find_thread_group_by_pid(pgid) {
                ctx.tasks.set_nice(tg, prio, can_raise).map(|()| 0)
            } else {
                Err(Errno::ESRCH)
            }
        }
        PRIO_USER => {
            if who == 0 {
                ctx.tasks
                    .set_nice(ctx.thread_group, prio, can_raise)
                    .map(|()| 0)
            } else {
                Err(Errno::ESRCH)
            }
        }
        _ => Err(Errno::EINVAL),
    };
    res.into()
}
