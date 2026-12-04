//! `unshare(2)` — disassociate parts of the execution context and grant user-namespace caps.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_UNSHARE as SYS_UNSHARE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_UNSHARE as SYS_UNSHARE_X86_64;
use rvisor_kernel_task::CapSets;

use crate::process::{
    CLONE_FILES, CLONE_FS, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID,
    CLONE_NEWUSER, CLONE_NEWUTS, CLONE_SIGHAND, CLONE_SYSVSEM, CLONE_THREAD, CLONE_VM,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "unshare";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_UNSHARE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_UNSHARE_X86_64 as usize);

/// Linux `CLONE_NEWTIME` (`include/uapi/linux/sched.h`).
const CLONE_NEWTIME: u64 = 0x0000_0080;
/// Linux `CAP_SYS_ADMIN` capability bit (`include/uapi/linux/capability.h`).
const CAP_SYS_ADMIN: u32 = 21;

const PRIVILEGED_NS_FLAGS: u64 = CLONE_NEWNS
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWNET
    | CLONE_NEWPID
    | CLONE_NEWCGROUP
    | CLONE_NEWTIME;

const VALID_UNSHARE_FLAGS: u64 = CLONE_THREAD
    | CLONE_FS
    | CLONE_SIGHAND
    | CLONE_VM
    | CLONE_FILES
    | CLONE_SYSVSEM
    | CLONE_NEWUSER
    | PRIVILEGED_NS_FLAGS;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let flags = args.args[0];
    if flags == 0 {
        return SyscallOutcome::Return(0);
    }
    if (flags & !VALID_UNSHARE_FLAGS) != 0 {
        return Errno::EINVAL.into();
    }

    let is_multithreaded = ctx
        .tasks
        .thread_group_tasks(ctx.thread_group)
        .is_some_and(|tasks| tasks.len() > 1);
    if (flags & (CLONE_NEWUSER | CLONE_THREAD | CLONE_SIGHAND | CLONE_VM)) != 0 && is_multithreaded
    {
        return Errno::EINVAL.into();
    }

    // Creating non-user namespaces requires `CAP_SYS_ADMIN`, unless `CLONE_NEWUSER`
    // is passed in the same call (Linux creates the user namespace first, granting
    // full capabilities inside it before creating the other namespaces).
    if (flags & PRIVILEGED_NS_FLAGS) != 0 && (flags & CLONE_NEWUSER) == 0 {
        let caps = ctx.tasks.caps(ctx.owner.handle());
        if (caps.effective & (1u64 << CAP_SYS_ADMIN)) == 0 {
            return Errno::EPERM.into();
        }
    }

    if (flags & CLONE_NEWUSER) != 0
        && let Err(err) = ctx.tasks.set_caps(ctx.owner.handle(), CapSets::ROOT)
    {
        return err.into();
    }

    SyscallOutcome::Return(0)
}
