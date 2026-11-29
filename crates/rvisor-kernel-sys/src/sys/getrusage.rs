//! `getrusage(2)` — fill a 144-byte `struct rusage`.
//!
//! CPU time and fault accounting are not tracked yet, so every field is zero.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETRUSAGE as SYS_GETRUSAGE_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETRUSAGE as SYS_GETRUSAGE_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getrusage";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETRUSAGE_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETRUSAGE_X86_64 as usize);

pub const RUSAGE_SIZE: usize = 144;
const RUSAGE_SELF: i32 = 0;
const RUSAGE_CHILDREN: i32 = -1;
const RUSAGE_THREAD: i32 = 1;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if !matches!(args.args[0] as i32, RUSAGE_SELF | RUSAGE_CHILDREN | RUSAGE_THREAD) {
        return Errno::EINVAL.into();
    }
    match ctx.copy_out(args.args[1], &[0u8; RUSAGE_SIZE]) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
