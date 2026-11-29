//! `getgroups(2)` — the fixed root identity has no supplementary groups.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETGROUPS as SYS_GETGROUPS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETGROUPS as SYS_GETGROUPS_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getgroups";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETGROUPS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETGROUPS_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if (args.args[0] as i32) < 0 {
        return Errno::EINVAL.into();
    }
    SyscallOutcome::Return(0)
}
