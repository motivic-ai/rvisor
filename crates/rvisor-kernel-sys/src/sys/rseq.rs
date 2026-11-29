//! `rseq(2)` — deliberately `ENOSYS`.
//!
//! Restartable sequences need the kernel to abort a critical section on
//! preemption or signal delivery; until the run loop does that, reporting
//! `ENOSYS` makes glibc (`__rseq_size = 0`) and tcmalloc fall back to their
//! non-rseq paths, as they do on kernels older than 4.18 and under gVisor
//! configurations without rseq.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_RSEQ as SYS_RSEQ_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RSEQ as SYS_RSEQ_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rseq";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RSEQ_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RSEQ_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    Errno::ENOSYS.into()
}
