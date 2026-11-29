//! `clone(2)` — create a thread or process.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::syscall::SYS_CLONE as SYS_CLONE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CLONE as SYS_CLONE_X86_64;

use crate::process::{CLONE_PIDFD, CloneArgs, do_clone};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "clone";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLONE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CLONE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [flags, stack, parent_tid, a3, a4, _] = args.args;
    if flags & CLONE_PIDFD != 0 {
        return Errno::EINVAL.into();
    }
    // arm64: (flags, stack, parent_tid, tls, child_tid); x86-64: (flags, stack, parent_tid, child_tid, tls).
    let (child_tid, tls) = match ctx.arch() {
        ArchKind::Arm64 => (a4, a3),
        ArchKind::X86_64 => (a3, a4),
    };
    do_clone(ctx, CloneArgs::from_clone(flags, stack, parent_tid, child_tid, tls))
}
