//! `getrandom(2)` — fill a guest buffer from `Host::fill_random` (Rule H1).
//!
//! The host source never blocks, so `GRND_NONBLOCK`/`GRND_RANDOM`/`GRND_INSECURE`
//! only matter for validation; a single call returns at most 32 MiB - 1 bytes.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETRANDOM as SYS_GETRANDOM_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETRANDOM as SYS_GETRANDOM_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getrandom";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETRANDOM_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETRANDOM_X86_64 as usize);

const GRND_NONBLOCK: u32 = 1;
const GRND_RANDOM: u32 = 2;
const GRND_INSECURE: u32 = 4;
const MAX_GETRANDOM: u64 = (32 << 20) - 1;
const CHUNK: usize = 4096;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let buf = args.args[0];
    let len = args.args[1].min(MAX_GETRANDOM);
    let flags = args.args[2] as u32;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0
        || flags & (GRND_RANDOM | GRND_INSECURE) == (GRND_RANDOM | GRND_INSECURE)
    {
        return Errno::EINVAL.into();
    }
    let mut chunk = [0u8; CHUNK];
    let mut done = 0u64;
    while done < len {
        let n = ((len - done) as usize).min(CHUNK);
        if rvisor_kernel_core::host().fill_random(&mut chunk[..n]).is_err() {
            return Errno::EIO.into();
        }
        if let Err(err) = ctx.copy_out(buf + done, &chunk[..n]) {
            return if done == 0 { err.into() } else { SyscallOutcome::Return(done) };
        }
        done += n as u64;
    }
    SyscallOutcome::Return(done)
}
