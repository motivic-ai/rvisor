//! `uname(2)` — fill a 390-byte `struct utsname` (six 65-byte NUL-padded fields).
//!
//! The release matches `/proc/version` (`6.6.0-rvisor`); `machine` follows the guest ISA.
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::syscall::SYS_UNAME as SYS_UNAME_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_UNAME as SYS_UNAME_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "uname";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_UNAME_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_UNAME_X86_64 as usize);

pub const UTS_FIELD_LEN: usize = 65;
pub const UTSNAME_SIZE: usize = 6 * UTS_FIELD_LEN;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let machine = match ctx.arch() {
        ArchKind::Arm64 => "aarch64",
        ArchKind::X86_64 => "x86_64",
    };
    let fields = [
        "Linux",
        "localhost",
        "6.6.0-rvisor",
        "#1 SMP PREEMPT_DYNAMIC",
        machine,
        "(none)",
    ];
    let mut buf = [0u8; UTSNAME_SIZE];
    for (i, f) in fields.iter().enumerate() {
        buf[i * UTS_FIELD_LEN..i * UTS_FIELD_LEN + f.len()].copy_from_slice(f.as_bytes());
    }
    match ctx.copy_out(args.args[0], &buf) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
