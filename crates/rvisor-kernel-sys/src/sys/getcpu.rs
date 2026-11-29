//! `getcpu(2)` — the caller is always reported on CPU 0, NUMA node 0.
use rvisor_kernel_arch::arm64::syscall::SYS_GETCPU as SYS_GETCPU_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETCPU as SYS_GETCPU_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getcpu";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETCPU_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETCPU_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    for ptr in [args.args[0], args.args[1]] {
        if ptr != 0
            && let Err(err) = ctx.write_u32(ptr, 0)
        {
            return err.into();
        }
    }
    SyscallOutcome::Return(0)
}
