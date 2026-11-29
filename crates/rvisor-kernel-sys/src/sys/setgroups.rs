//! `setgroups(2)` — fixed root identity: a list whose entries are all `0` keeps
//! the identity (`initgroups("root", 0)` in root daemons); any other group is
//! `EPERM`, more than `NGROUPS_MAX` entries `EINVAL`. The list is not stored:
//! `getgroups` keeps reporting no supplementary groups.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETGROUPS as SYS_SETGROUPS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETGROUPS as SYS_SETGROUPS_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setgroups";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETGROUPS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETGROUPS_X86_64 as usize);

const NGROUPS_MAX: i64 = 65536;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let n = args.args[0] as i32 as i64;
    if !(0..=NGROUPS_MAX).contains(&n) {
        return Errno::EINVAL.into();
    }
    let mut list = vec![0u8; n as usize * 4];
    if let Err(err) = ctx.copy_in(args.args[1], &mut list) {
        return err.into();
    }
    if list.iter().all(|&b| b == 0) {
        SyscallOutcome::Return(0)
    } else {
        Errno::EPERM.into()
    }
}
