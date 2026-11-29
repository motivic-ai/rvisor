//! `prlimit64(2)` — get and/or set a process's resource limit (`pid` 0 = caller).
//!
//! Limits are stored per thread group and inherited by children. Only
//! `RLIMIT_NOFILE` is enforced, and only for the caller's own process (through
//! its `FdTable`): setting it on another process records the value without
//! changing that process's descriptor ceiling.
use crate::sys::_task::{do_prlimit, read_rlimit, write_rlimit};
use crate::sys::_task::target_thread_group;
use rvisor_kernel_arch::arm64::syscall::SYS_PRLIMIT64 as SYS_PRLIMIT64_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PRLIMIT64 as SYS_PRLIMIT64_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "prlimit64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PRLIMIT64_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PRLIMIT64_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let resource = args.args[1] as u32;
    let new_ptr = args.args[2];
    let old_ptr = args.args[3];
    let tg = match target_thread_group(ctx, pid) {
        Ok(tg) => tg,
        Err(err) => return err.into(),
    };
    let new = if new_ptr != 0 {
        match read_rlimit(ctx, new_ptr) {
            Ok(l) => Some(l),
            Err(err) => return err.into(),
        }
    } else {
        None
    };
    let old = match do_prlimit(ctx, tg, resource, new) {
        Ok(old) => old,
        Err(err) => return err.into(),
    };
    if old_ptr != 0
        && let Err(err) = write_rlimit(ctx, old_ptr, old)
    {
        return err.into();
    }
    SyscallOutcome::Return(0)
}
