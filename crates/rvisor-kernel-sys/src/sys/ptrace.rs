//! `ptrace(2)` — process tracing (`PTRACE_TRACEME`, `PTRACE_ATTACH`, `PTRACE_SEIZE`,
//! `PTRACE_SETOPTIONS`, `PTRACE_CONT`, `PTRACE_DETACH`, `PTRACE_KILL`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SigInfo};
use rvisor_kernel_arch::arm64::syscall::SYS_PTRACE as SYS_PTRACE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PTRACE as SYS_PTRACE_X86_64;

use crate::sys::_task::{KickTarget, kick_receivers, target_thread_group};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "ptrace";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PTRACE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PTRACE_X86_64 as usize);

const PTRACE_TRACEME: u64 = 0;
const PTRACE_CONT: u64 = 7;
const PTRACE_KILL: u64 = 8;
const PTRACE_ATTACH: u64 = 16;
const PTRACE_DETACH: u64 = 17;
const PTRACE_SETOPTIONS: u64 = 0x4200;
const PTRACE_SEIZE: u64 = 0x4206;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [request, pid, _addr, data, _, _] = args.args;
    let res = match request {
        PTRACE_TRACEME => ctx.tasks.ptrace_traceme(ctx.thread_group).map(|()| 0),
        PTRACE_ATTACH => {
            let pid = pid as i32;
            if pid <= 0 {
                Err(Errno::ESRCH)
            } else {
                target_thread_group(ctx, pid).and_then(|target| {
                    ctx.tasks
                        .ptrace_attach(ctx.thread_group, target, true, ctx.thread)?;
                    kick_receivers(ctx, KickTarget::Group(target));
                    Ok(0)
                })
            }
        }
        PTRACE_SEIZE => {
            let pid = pid as i32;
            if pid <= 0 {
                Err(Errno::ESRCH)
            } else {
                target_thread_group(ctx, pid).and_then(|target| {
                    ctx.tasks
                        .ptrace_attach(ctx.thread_group, target, false, ctx.thread)?;
                    Ok(0)
                })
            }
        }
        PTRACE_SETOPTIONS => {
            let pid = pid as i32;
            if pid <= 0 {
                Err(Errno::ESRCH)
            } else {
                target_thread_group(ctx, pid).and_then(|target| {
                    let opts = u32::try_from(data).map_err(|_| Errno::EINVAL)?;
                    ctx.tasks
                        .ptrace_setoptions(ctx.thread_group, target, opts)?;
                    Ok(0)
                })
            }
        }
        PTRACE_CONT | PTRACE_DETACH => {
            let pid = pid as i32;
            if pid <= 0 {
                Err(Errno::ESRCH)
            } else {
                let detach = request == PTRACE_DETACH;
                let sig = data as i32;
                target_thread_group(ctx, pid).and_then(|target| {
                    ctx.tasks
                        .ptrace_cont(ctx.thread_group, target, sig, detach, ctx.thread)?;
                    kick_receivers(ctx, KickTarget::Group(target));
                    Ok(0)
                })
            }
        }
        PTRACE_KILL => {
            let pid = pid as i32;
            if pid <= 0 {
                Err(Errno::ESRCH)
            } else {
                target_thread_group(ctx, pid).and_then(|target| {
                    if ctx.tasks.ptrace_tracer(target) != ctx.thread_group {
                        return Err(Errno::ESRCH);
                    }
                    let _ = ctx.tasks.queue_group_signal(
                        target,
                        SIGKILL,
                        SigInfo::default(),
                        ctx.thread,
                    );
                    let _ = ctx
                        .tasks
                        .ptrace_cont(ctx.thread_group, target, 0, false, ctx.thread);
                    kick_receivers(ctx, KickTarget::Group(target));
                    Ok(0)
                })
            }
        }
        _ => Err(Errno::EIO),
    };
    res.into()
}
