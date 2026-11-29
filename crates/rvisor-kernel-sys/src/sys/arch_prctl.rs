//! `arch_prctl(2)` — x86-64 architecture-specific thread state (`FS`/`GS` base).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::x86_64::arch_prctl::{
    ARCH_GET_FS, ARCH_GET_GS, ARCH_SET_FS, ARCH_SET_GS,
};
use rvisor_kernel_arch::x86_64::is_guest_user_addr;
use rvisor_kernel_arch::x86_64::syscall::SYS_ARCH_PRCTL;

use crate::arch_regs::{
    set_x86_64_fs_base, set_x86_64_gs_base, x86_64_fs_base, x86_64_gs_base,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "arch_prctl";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_ARCH_PRCTL as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if ctx.mm.arch() != ArchKind::X86_64 {
        return Errno::ENOSYS.into();
    }
    let Ok(code) = u64::try_from(args.args[0] as i32) else {
        return Errno::EINVAL.into();
    };
    let addr = args.args[1];

    match code {
        ARCH_SET_FS => {
            if !is_guest_user_addr(addr) {
                return Errno::EPERM.into();
            }
            set_x86_64_fs_base(ctx.tasks, ctx.owner, addr);
            SyscallOutcome::Return(0)
        }
        ARCH_GET_FS => {
            let fs_base = x86_64_fs_base(ctx.tasks, ctx.owner);
            match ctx.copy_out(addr, &fs_base.to_le_bytes()) {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        ARCH_SET_GS => {
            if !is_guest_user_addr(addr) {
                return Errno::EPERM.into();
            }
            set_x86_64_gs_base(ctx.tasks, ctx.owner, addr);
            SyscallOutcome::Return(0)
        }
        ARCH_GET_GS => {
            let gs_base = x86_64_gs_base(ctx.tasks, ctx.owner);
            match ctx.copy_out(addr, &gs_base.to_le_bytes()) {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        _ => Errno::EINVAL.into(),
    }
}
