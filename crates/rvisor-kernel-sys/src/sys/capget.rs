//! `capget(2)` — the capability sets of the caller or of another thread.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_CAPGET;
use rvisor_kernel_arch::x86_64::syscall::SYS_CAPGET as SYS_CAPGET_X86_64;

use crate::sys::_caps::{CAP_DATA_SIZE, validate_version};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "capget";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CAPGET as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CAPGET_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [header, data, ..] = args.args;
    let words = match validate_version(ctx, header) {
        Ok(n) => n,
        Err(Errno::EINVAL) if data == 0 => return SyscallOutcome::Return(0),
        Err(err) => return err.into(),
    };
    if data == 0 {
        return SyscallOutcome::Return(0);
    }
    let pid = match ctx.read_i32(header + 4) {
        Ok(p) if p < 0 => return Errno::EINVAL.into(),
        Ok(p) => p as u32,
        Err(err) => return err.into(),
    };
    let task = if pid == 0 {
        ctx.owner.handle()
    } else {
        match ctx.tasks.find_task_by_tid(pid) {
            Some(t) => t,
            None => return Errno::ESRCH.into(),
        }
    };
    let caps = ctx.tasks.caps(task);
    let mut buf = [0u8; 2 * CAP_DATA_SIZE];
    for i in 0..words {
        let shift = 32 * i;
        let at = i * CAP_DATA_SIZE;
        buf[at..at + 4].copy_from_slice(&((caps.effective >> shift) as u32).to_le_bytes());
        buf[at + 4..at + 8].copy_from_slice(&((caps.permitted >> shift) as u32).to_le_bytes());
        buf[at + 8..at + 12].copy_from_slice(&((caps.inheritable >> shift) as u32).to_le_bytes());
    }
    match ctx.copy_out(data, &buf[..words * CAP_DATA_SIZE]) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
