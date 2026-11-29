//! `membarrier(2)` — deliberately `ENOSYS`.
//!
//! Callers (liburcu, some JITs) probe with `MEMBARRIER_CMD_QUERY` and fall back to
//! ordinary fences when the syscall is missing, as on pre-4.3 kernels.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_MEMBARRIER as SYS_MEMBARRIER_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_MEMBARRIER as SYS_MEMBARRIER_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "membarrier";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MEMBARRIER_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_MEMBARRIER_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    Errno::ENOSYS.into()
}
