//! `prctl(2)` — `PR_SET_NAME`/`PR_GET_NAME`, `PR_SET_PDEATHSIG`/`PR_GET_PDEATHSIG`,
//! `PR_SET_DUMPABLE`/`PR_GET_DUMPABLE`, `PR_SET_CHILD_SUBREAPER`/
//! `PR_GET_CHILD_SUBREAPER`, and `PR_SET_NO_NEW_PRIVS`/`PR_GET_NO_NEW_PRIVS`;
//! every other option is `EINVAL`.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_PRCTL as SYS_PRCTL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PRCTL as SYS_PRCTL_X86_64;
use rvisor_kernel_task::TASK_COMM_LEN;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "prctl";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PRCTL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PRCTL_X86_64 as usize);

const PR_SET_PDEATHSIG: i32 = 1;
const PR_GET_PDEATHSIG: i32 = 2;
const PR_GET_DUMPABLE: i32 = 3;
const PR_SET_DUMPABLE: i32 = 4;
const PR_SET_NAME: i32 = 15;
const PR_GET_NAME: i32 = 16;
const PR_SET_CHILD_SUBREAPER: i32 = 36;
const PR_GET_CHILD_SUBREAPER: i32 = 37;
const PR_SET_NO_NEW_PRIVS: i32 = 38;
const PR_GET_NO_NEW_PRIVS: i32 = 39;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let arg2 = args.args[1];
    let task = ctx.owner.handle();
    let res = match args.args[0] as i32 {
        PR_SET_PDEATHSIG => i32::try_from(arg2)
            .map_err(|_| Errno::EINVAL)
            .and_then(|sig| ctx.tasks.set_pdeathsig(task, sig))
            .map(|()| 0),
        PR_GET_PDEATHSIG => ctx.write_i32(arg2, ctx.tasks.pdeathsig(task)).map(|()| 0),
        PR_GET_DUMPABLE => ctx.tasks.dumpable(ctx.thread_group).map(u64::from),
        PR_SET_DUMPABLE => u32::try_from(arg2)
            .map_err(|_| Errno::EINVAL)
            .and_then(|v| ctx.tasks.set_dumpable(ctx.thread_group, v))
            .map(|()| 0),
        PR_SET_NAME => read_comm(ctx, arg2).map(|name| {
            ctx.tasks.set_comm(task, &name);
            0
        }),
        PR_GET_NAME => ctx.copy_out(arg2, &ctx.tasks.comm(task)).map(|()| 0),
        PR_SET_CHILD_SUBREAPER => ctx
            .tasks
            .set_child_subreaper(ctx.thread_group, arg2 != 0)
            .map(|()| 0),
        PR_GET_CHILD_SUBREAPER => {
            let on = ctx
                .tasks
                .is_child_subreaper(ctx.thread_group)
                .unwrap_or(false);
            ctx.write_i32(arg2, i32::from(on)).map(|()| 0)
        }
        PR_SET_NO_NEW_PRIVS => {
            if arg2 != 1 || args.args[2] != 0 || args.args[3] != 0 || args.args[4] != 0 {
                Err(Errno::EINVAL)
            } else {
                ctx.tasks.set_no_new_privs(task).map(|()| 0)
            }
        }
        PR_GET_NO_NEW_PRIVS => {
            if arg2 != 0 || args.args[2] != 0 || args.args[3] != 0 || args.args[4] != 0 {
                Err(Errno::EINVAL)
            } else {
                Ok(u64::from(ctx.tasks.no_new_privs(task)))
            }
        }
        _ => Err(Errno::EINVAL),
    };
    res.into()
}

/// Copy at most 15 bytes (stopping at NUL) without requiring a terminator, as Linux does.
fn read_comm(ctx: &SyscallCtx<'_>, ptr: u64) -> Result<[u8; TASK_COMM_LEN], Errno> {
    let mut name = [0u8; TASK_COMM_LEN];
    for (i, slot) in name.iter_mut().take(TASK_COMM_LEN - 1).enumerate() {
        let mut b = [0u8; 1];
        ctx.copy_in(ptr + i as u64, &mut b)?;
        if b[0] == 0 {
            break;
        }
        *slot = b[0];
    }
    Ok(name)
}
