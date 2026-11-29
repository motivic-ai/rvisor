//! `setgid(2)` — fixed root identity.
//!
//! The sandbox has a fixed root identity: only `0` (or `-1`, unchanged) is accepted;
//! any other ID is `EPERM` so code that drops privileges fails loudly instead of
//! silently staying root.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETGID as SYS_SETGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETGID as SYS_SETGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setgid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETGID_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    match args.args[0] as u32 {
        0 => SyscallOutcome::Return(0),
        u32::MAX => Errno::EINVAL.into(),
        _ => Errno::EPERM.into(),
    }
}
