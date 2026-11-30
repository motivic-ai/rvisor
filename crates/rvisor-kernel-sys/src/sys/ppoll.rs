//! `ppoll(2)` — poll a set of descriptors with `timespec` timeout and optional atomic `sigmask`.

use rvisor_kernel_arch::arm64::syscall::SYS_PPOLL as SYS_PPOLL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PPOLL as SYS_PPOLL_X86_64;
use rvisor_kernel_task::{ClockId, Deadline, timespec_to_nanos};

use crate::sys::_sock::{poll_impl, resumed_restart_deadline};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "ppoll";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PPOLL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PPOLL_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let fds_ptr = args.args[0];
    let nfds = args.args[1];
    let tmo_p = args.args[2];
    let sigmask_ptr = args.args[3];
    let sigsetsize = args.args[4];

    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let deadline = if let Some(saved) = resumed_restart_deadline(ctx, current_pc) {
        Some(saved)
    } else if tmo_p == 0 {
        None
    } else {
        let ts = match ctx.read_timespec(tmo_p) {
            Ok(t) => t,
            Err(err) => return err.into(),
        };
        let ns = match timespec_to_nanos(ts) {
            Ok(n) => n,
            Err(err) => return err.into(),
        };
        if ns == 0 {
            Some(Deadline::new(ClockId::Monotonic, 0))
        } else {
            Some(
                ctx.tasks
                    .clock_rebase()
                    .deadline_after(ClockId::Monotonic, ns),
            )
        }
    };

    poll_impl(ctx, fds_ptr, nfds, tmo_p, deadline, sigmask_ptr, sigsetsize)
}
