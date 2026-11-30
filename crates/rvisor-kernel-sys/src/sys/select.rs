//! `select(2)` — wait for descriptors in `fd_set`s with a `timeval` timeout (x86-64 only).

use rvisor_kernel_arch::x86_64::syscall::SYS_SELECT as SYS_SELECT_X86_64;

use crate::sys::_sock::{SelectTimeout, select_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "select";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SELECT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [nfds, r, w, x, tmo, _] = args.args;
    select_impl(ctx, nfds, [r, w, x], tmo, SelectTimeout::Micros, None)
}
