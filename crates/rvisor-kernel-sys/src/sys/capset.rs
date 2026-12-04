//! `capset(2)` — change the caller's effective, permitted and inheritable sets
//! under Linux's `cap_capset` rules (no raising permitted, effective within permitted).
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_CAPSET;
use rvisor_kernel_arch::x86_64::syscall::SYS_CAPSET as SYS_CAPSET_X86_64;

use crate::sys::_caps::{CAP_DATA_SIZE, validate_version};
use crate::sys::_task::self_tid;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "capset";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CAPSET as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CAPSET_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [header, data, ..] = args.args;
    let words = match validate_version(ctx, header) {
        Ok(n) => n,
        Err(err) => return err.into(),
    };
    match ctx.read_i32(header + 4) {
        Ok(0) => {}
        Ok(p) if p as u32 == self_tid(ctx) => {}
        Ok(_) => return Errno::EPERM.into(),
        Err(err) => return err.into(),
    }
    let mut buf = [0u8; 2 * CAP_DATA_SIZE];
    if let Err(err) = ctx.copy_in(data, &mut buf[..words * CAP_DATA_SIZE]) {
        return err.into();
    }
    let word = |i: usize, field: usize| {
        let at = i * CAP_DATA_SIZE + field * 4;
        u64::from(u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())) << (32 * i)
    };
    let set = |field| (0..words).fold(0u64, |acc, i| acc | word(i, field));
    let task = ctx.owner.handle();
    let res = ctx
        .tasks
        .caps(task)
        .capset(set(0), set(1), set(2))
        .and_then(|new| ctx.tasks.set_caps(task, new));
    match res {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
