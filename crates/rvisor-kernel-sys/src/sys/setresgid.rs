//! `setresgid(2)` — fixed root identity.
//!
//! The sandbox has a fixed root identity: only `0` (or `-1`, unchanged) is accepted;
//! any other ID is `EPERM` so code that drops privileges fails loudly instead of
//! silently staying root.
use rvisor_kernel_abi::errno::Errno;
use crate::sys::_task::is_root_or_unchanged;
use rvisor_kernel_arch::arm64::syscall::SYS_SETRESGID as SYS_SETRESGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETRESGID as SYS_SETRESGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setresgid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETRESGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETRESGID_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if args.args[..3].iter().all(|&id| is_root_or_unchanged(id as u32)) {
        SyscallOutcome::Return(0)
    } else {
        Errno::EPERM.into()
    }
}
