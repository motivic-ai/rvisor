//! x86-64 general-purpose registers (`UserRegs`), `RFLAGS` sanitization,
//! `arch_prctl` codes, and ptrace regset identifiers.

use super::{SYSCALL_INSN_LEN, syscall};

/// x86-64 `RFLAGS` / `EFLAGS` bit definitions (`uapi/asm/processor-flags.h`).
pub mod eflags {
    /// Carry Flag (bit 0).
    pub const CF: u64 = 1 << 0;
    /// Architectural reserved bit 1 (always set in x86 EFLAGS).
    pub const FIXED: u64 = 1 << 1;
    /// Parity Flag (bit 2).
    pub const PF: u64 = 1 << 2;
    /// Auxiliary Carry Flag (bit 4).
    pub const AF: u64 = 1 << 4;
    /// Zero Flag (bit 6).
    pub const ZF: u64 = 1 << 6;
    /// Sign Flag (bit 7).
    pub const SF: u64 = 1 << 7;
    /// Trap Flag (bit 8).
    pub const TF: u64 = 1 << 8;
    /// Interrupt Enable Flag (bit 9).
    pub const IF: u64 = 1 << 9;
    /// Direction Flag (bit 10).
    pub const DF: u64 = 1 << 10;
    /// Overflow Flag (bit 11).
    pub const OF: u64 = 1 << 11;
    /// I/O Privilege Level (bits 12..=13).
    pub const IOPL: u64 = 3 << 12;
    /// Nested Task Flag (bit 14).
    pub const NT: u64 = 1 << 14;
    /// Resume Flag (bit 16).
    pub const RF: u64 = 1 << 16;
    /// Virtual-8086 Mode Flag (bit 17).
    pub const VM: u64 = 1 << 17;
    /// Alignment Check / Access Control Flag (bit 18).
    pub const AC: u64 = 1 << 18;
    /// Virtual Interrupt Flag (bit 19).
    pub const VIF: u64 = 1 << 19;
    /// Virtual Interrupt Pending Flag (bit 20).
    pub const VIP: u64 = 1 << 20;
    /// CPUID Detection Flag (bit 21).
    pub const ID: u64 = 1 << 21;

    /// Initial `RFLAGS` for a freshly started 64-bit user task (`IF | FIXED = 0x202`).
    pub const DEFAULT_USER_EFLAGS: u64 = IF | FIXED;

    /// Mask of `RFLAGS` bits restorable by `rt_sigreturn` (Linux `FIX_EFLAGS`).
    pub const RESTORABLE_MASK: u64 = AC | OF | DF | TF | SF | ZF | AF | PF | CF | RF;

    /// Alias for [`RESTORABLE_MASK`] matching the Linux kernel macro name `FIX_EFLAGS`.
    pub const FIX_EFLAGS: u64 = RESTORABLE_MASK;

    /// Mask of `RFLAGS` bits mutable via `ptrace(PTRACE_SETREGS)` (Linux `FLAG_MASK`).
    pub const PTRACE_MUTABLE_MASK: u64 = CF | PF | AF | ZF | SF | TF | DF | OF | RF | AC | NT;

    /// Strictly sanitize `saved` `RFLAGS` from a guest signal frame during `rt_sigreturn`.
    ///
    /// Restores only [`FIX_EFLAGS`] bits from `saved`, preserves `ID` from
    /// `current`, enforces `IF | FIXED`, and clears `IOPL`, `NT`, `VM`, `VIF`,
    /// `VIP`, and all architectural reserved bits.
    pub const fn sanitize_for_sigreturn(current: u64, saved: u64) -> u64 {
        (current & ID) | IF | FIXED | (saved & FIX_EFLAGS)
    }

    /// Strictly sanitize `requested` `RFLAGS` during `ptrace(PTRACE_SETREGS)`.
    pub const fn sanitize_for_ptrace(current: u64, requested: u64) -> u64 {
        (current & ID) | IF | FIXED | (requested & PTRACE_MUTABLE_MASK)
    }
}

/// Linux `arch_prctl(2)` subfunction codes (`uapi/asm/prctl.h`).
pub mod arch_prctl {
    pub const ARCH_SET_GS: u64 = 0x1001;
    pub const ARCH_SET_FS: u64 = 0x1002;
    pub const ARCH_GET_FS: u64 = 0x1003;
    pub const ARCH_GET_GS: u64 = 0x1004;
    pub const ARCH_GET_CPUID: u64 = 0x1011;
    pub const ARCH_SET_CPUID: u64 = 0x1012;
}

/// Linux `NT_*` ptrace regset identifiers on x86-64 (`uapi/linux/elf.h`).
pub mod regset {
    pub const NT_PRSTATUS: usize = 1;
    pub const NT_PRFPREG: usize = 2;
    pub const NT_X86_XSTATE: usize = 0x202;
}

/// Exact Linux x86-64 `struct user_regs_struct` layout transferred by
/// `PTRACE_GETREGS` / `PTRACE_GETREGSET(NT_PRSTATUS)` (216 bytes, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct UserRegs {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub orig_rax: u64,
    pub rip: u64,
    pub cs: u64,
    pub eflags: u64,
    pub rsp: u64,
    pub ss: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    pub ds: u64,
    pub es: u64,
    pub fs: u64,
    pub gs: u64,
}

impl UserRegs {
    pub const SIZE: usize = 216;

    /// Platform-backend helper: snapshot `rax` into `orig_rax` upon syscall entry
    /// (used by KVM and seccomp-trap backends before returning `Exit::Syscall`;
    /// Linux `PTRACE_SYSEMU` already populates `orig_rax` and overwrites `rax = -ENOSYS`).
    pub fn save_orig_rax(&mut self) {
        self.orig_rax = self.rax;
    }

    /// Rewind `rip` by one `syscall` instruction (2 bytes) and restore `rax = orig_rax`.
    pub fn prepare_syscall_restart(&mut self) {
        self.rip = self.rip.wrapping_sub(SYSCALL_INSN_LEN);
        self.rax = self.orig_rax;
    }

    /// Rewind `rip` by one `syscall` instruction (2 bytes) and set `rax = SYS_RESTART_SYSCALL` (219).
    pub fn prepare_restart_syscall_block(&mut self) {
        self.rip = self.rip.wrapping_sub(SYSCALL_INSN_LEN);
        self.rax = syscall::SYS_RESTART_SYSCALL;
    }
}

/// x86-64 guest general register state passed across `Platform::run` (216 bytes, zero padding).
///
/// Identical to Linux `struct user_regs_struct` ([`UserRegs`]). Floating-point /
/// XSAVE state ([`super::FpState`] or variable-sized XSAVE buffer) is stored separately
/// rather than copied by value on every trap.
pub type Regs = UserRegs;

#[cfg(test)]
#[path = "regs_test.rs"]
mod tests;
