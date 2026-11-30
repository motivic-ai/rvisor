//! `clone3(2)` — create a thread or process from a `struct clone_args`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_CLONE3 as SYS_CLONE3_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CLONE3 as SYS_CLONE3_X86_64;

use crate::process::{CLONE_PARENT, CLONE_PIDFD, CLONE_THREAD, CSIGNAL, CloneArgs, do_clone};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "clone3";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLONE3_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CLONE3_X86_64 as usize);

/// `CLONE_ARGS_SIZE_VER0`: flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls.
const CLONE_ARGS_SIZE_VER0: usize = 64;
const CLONE_ARGS_MAX: usize = 4096;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let size = args.args[1] as usize;
    if !(CLONE_ARGS_SIZE_VER0..=CLONE_ARGS_MAX).contains(&size) {
        return Errno::EINVAL.into();
    }
    let mut buf = vec![0u8; size];
    if let Err(e) = ctx.copy_in(args.args[0], &mut buf) {
        return e.into();
    }
    let w = |i: usize| u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
    // Fields past what we understand (set_tid, cgroup) must be zero.
    if buf[CLONE_ARGS_SIZE_VER0..].iter().any(|&b| b != 0) {
        return Errno::E2BIG.into();
    }
    let (flags, child_tid, parent_tid, exit_signal, stack, stack_size, tls) =
        (w(0), w(2), w(3), w(4), w(5), w(6), w(7));
    if flags & (CLONE_PIDFD | CSIGNAL) != 0 || exit_signal > 64 {
        return Errno::EINVAL.into();
    }
    if flags & (CLONE_PARENT | CLONE_THREAD) != 0 && exit_signal != 0 {
        return Errno::EINVAL.into();
    }
    if (stack == 0) != (stack_size == 0) {
        return Errno::EINVAL.into();
    }
    do_clone(
        ctx,
        CloneArgs {
            flags,
            exit_signal,
            stack: stack.wrapping_add(stack_size),
            parent_tid,
            child_tid,
            tls,
        },
    )
}
