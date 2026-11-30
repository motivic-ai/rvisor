//! `sysinfo(2)` — fill a 112-byte 64-bit `struct sysinfo`.
//!
//! Uptime comes from `CLOCK_BOOTTIME`, `procs` from the live task count, and the
//! memory figures from the sandbox defaults (`mem_unit = 1`); load averages,
//! swap and high memory are zero.
use rvisor_kernel_task::ClockId;

use crate::sys::_task::SANDBOX_TOTAL_RAM;
use rvisor_kernel_arch::arm64::syscall::SYS_SYSINFO as SYS_SYSINFO_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SYSINFO as SYS_SYSINFO_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sysinfo";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SYSINFO_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SYSINFO_X86_64 as usize);

pub const SYSINFO_SIZE: usize = 112;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let mut buf = [0u8; SYSINFO_SIZE];
    let uptime = ctx.tasks.now_nanos(ClockId::Boottime) / 1_000_000_000;
    let procs = ctx.tasks.alive_tasks().len().min(u16::MAX as usize) as u16;
    buf[0..8].copy_from_slice(&uptime.to_le_bytes());
    buf[32..40].copy_from_slice(&SANDBOX_TOTAL_RAM.to_le_bytes());
    buf[40..48].copy_from_slice(&SANDBOX_TOTAL_RAM.to_le_bytes());
    buf[80..82].copy_from_slice(&procs.to_le_bytes());
    buf[104..108].copy_from_slice(&1u32.to_le_bytes());
    match ctx.copy_out(args.args[0], &buf) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
