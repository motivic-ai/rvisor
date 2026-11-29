//! `getresuid(2)` — real, effective and saved IDs are all `0` (fixed root identity).
use rvisor_kernel_arch::arm64::syscall::SYS_GETRESUID as SYS_GETRESUID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETRESUID as SYS_GETRESUID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getresuid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETRESUID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETRESUID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    for &ptr in &args.args[..3] {
        if let Err(err) = ctx.write_u32(ptr, 0) {
            return err.into();
        }
    }
    SyscallOutcome::Return(0)
}
