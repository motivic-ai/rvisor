//! `setgroups(2)` — only the empty list (the fixed root identity's groups) is accepted;
//! a non-empty list is `EPERM`, more than `NGROUPS_MAX` entries `EINVAL`.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETGROUPS as SYS_SETGROUPS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETGROUPS as SYS_SETGROUPS_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setgroups";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETGROUPS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETGROUPS_X86_64 as usize);

const NGROUPS_MAX: u64 = 65536;

pub fn handle(_ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    match args.args[0] as i32 as i64 {
        n if n < 0 || n as u64 > NGROUPS_MAX => Errno::EINVAL.into(),
        0 => SyscallOutcome::Return(0),
        _ => Errno::EPERM.into(),
    }
}
