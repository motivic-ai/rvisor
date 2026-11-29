//! Lossless multi-architecture register and floating-point state codecs over
//! `rvisor-kernel-task`'s `TaskGeneralRegs` (288 bytes) and `TaskFpState` (528 bytes)
//! `Plain` columns.
//!
//! # Layout Invariants
//! - On `ArchKind::Arm64`, `TaskGeneralRegs` and `TaskFpState` map 1:1 to
//!   `rvisor_kernel_arch::arm64::{Regs, FpState}` via `TaskTables::{load_regs, store_regs}`.
//! - On `ArchKind::X86_64`, all 27 `u64` fields of `x86_64::UserRegs` (216 bytes)
//!   fit losslessly inside `TaskGeneralRegs` (36 `u64`s = 288 bytes) with the
//!   shared arch-neutral slots aligned to `rvisor-kernel-task` helpers:
//!   - `rax`      <-> `x[0]`       (syscall return value; `fork_process` zeroes `x[0]`)
//!   - `rsp`      <-> `sp`         (stack pointer; `sigaltstack` and `fork_process` use `sp`)
//!   - `rip`      <-> `pc`         (instruction pointer; `RestartRecord` PC matching uses `pc`)
//!   - `eflags`   <-> `pstate`     (processor flags)
//!   - `fs_base`  <-> `tpidr_el0`  (TLS base; `TaskTables::{tls, set_tls}` use `tpidr_el0`)
//!   - `orig_rax` <-> `orig_x0`    (saved syscall number for restart)
//!   - remaining 21 fields (`rdi..gs`) <-> `x[1..=21]`
//! - All 512 bytes of `x86_64::FpState` (FXSAVE area) fit losslessly inside
//!   `TaskFpState::vregs` (`[[u64; 2]; 32]` = 512 bytes), tagged in `fpsr` with
//!   [`X86_64_FP_TAG`] so an all-zero newly spawned `TaskFpState` defaults cleanly
//!   to `x86_64::FpState::default_user()` (`fcw = 0x037f`, `mxcsr = 0x1f80`,
//!   `mxcsr_mask = 0xffff`), while any explicitly saved state (even with custom
//!   zero `mxcsr`/`fcw`) round-trips bit-for-bit.

use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::SYSCALL_INSN_LEN as ARM64_SYSCALL_INSN_LEN;
use rvisor_kernel_arch::x86_64::{
    FpState as X86_64FpState, Regs as X86_64Regs, SYSCALL_INSN_LEN as X86_64_SYSCALL_INSN_LEN,
};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::PrivateOwner;
use rvisor_kernel_task::{TaskFpState, TaskGeneralRegs, TaskTables};

/// Tag written to `TaskFpState::fpsr` whenever an x86-64 FXSAVE payload has been
/// explicitly stored into `TaskFpState::vregs` (`"X86F"`).
const X86_64_FP_TAG: u32 = 0x5838_3646;

/// Width in bytes of the architecture's syscall trap instruction (`4` on arm64
/// `svc #0`, `2` on x86-64 `syscall`).
#[inline]
pub const fn syscall_insn_len(arch: ArchKind) -> u64 {
    match arch {
        ArchKind::Arm64 => ARM64_SYSCALL_INSN_LEN,
        ArchKind::X86_64 => X86_64_SYSCALL_INSN_LEN,
    }
}

/// Encode a full 216-byte `x86_64::UserRegs` into `TaskGeneralRegs` with zero loss.
#[inline]
pub const fn x86_64_to_task_general_regs(r: X86_64Regs) -> TaskGeneralRegs {
    let mut x = [0u64; 31];
    x[0] = r.rax;
    x[1] = r.rdi;
    x[2] = r.rsi;
    x[3] = r.rdx;
    x[4] = r.r10;
    x[5] = r.r8;
    x[6] = r.r9;
    x[7] = r.rcx;
    x[8] = r.r11;
    x[9] = r.rbx;
    x[10] = r.rbp;
    x[11] = r.r12;
    x[12] = r.r13;
    x[13] = r.r14;
    x[14] = r.r15;
    x[15] = r.cs;
    x[16] = r.ss;
    x[17] = r.gs_base;
    x[18] = r.ds;
    x[19] = r.es;
    x[20] = r.fs;
    x[21] = r.gs;
    TaskGeneralRegs {
        x,
        sp: r.rsp,
        pc: r.rip,
        pstate: r.eflags,
        tpidr_el0: r.fs_base,
        orig_x0: r.orig_rax,
    }
}

/// Decode a full 216-byte `x86_64::UserRegs` from `TaskGeneralRegs`.
#[inline]
pub const fn task_general_regs_to_x86_64(g: &TaskGeneralRegs) -> X86_64Regs {
    X86_64Regs {
        rax: g.x[0],
        rdi: g.x[1],
        rsi: g.x[2],
        rdx: g.x[3],
        r10: g.x[4],
        r8: g.x[5],
        r9: g.x[6],
        rcx: g.x[7],
        r11: g.x[8],
        rbx: g.x[9],
        rbp: g.x[10],
        r12: g.x[11],
        r13: g.x[12],
        r14: g.x[13],
        r15: g.x[14],
        cs: g.x[15],
        ss: g.x[16],
        gs_base: g.x[17],
        ds: g.x[18],
        es: g.x[19],
        fs: g.x[20],
        gs: g.x[21],
        rsp: g.sp,
        rip: g.pc,
        eflags: g.pstate,
        fs_base: g.tpidr_el0,
        orig_rax: g.orig_x0,
    }
}

/// Encode a 512-byte x86-64 FXSAVE [`X86_64FpState`] into [`TaskFpState`].
pub fn x86_64_fp_to_task_fp(fp: &X86_64FpState) -> TaskFpState {
    let raw = fp.to_le_bytes();
    let mut vregs = [[0u64; 2]; 32];
    for (i, pair) in vregs.iter_mut().enumerate() {
        let off = i * 16;
        pair[0] = u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        pair[1] = u64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
    }
    TaskFpState {
        vregs,
        fpsr: X86_64_FP_TAG,
        fpcr: 0,
        reserved: [0; 2],
    }
}

/// Decode a 512-byte x86-64 FXSAVE [`X86_64FpState`] from [`TaskFpState`].
///
/// An uninitialized all-zero `TaskFpState` (from a freshly spawned task) yields
/// [`X86_64FpState::default_user`] so x87/SSE exceptions start properly masked.
pub fn task_fp_to_x86_64_fp(task_fp: &TaskFpState) -> X86_64FpState {
    if task_fp.fpsr != X86_64_FP_TAG
        && task_fp.fpsr == 0
        && task_fp.fpcr == 0
        && task_fp.reserved == [0; 2]
        && task_fp.vregs == [[0; 2]; 32]
    {
        return X86_64FpState::default_user();
    }
    let mut raw = [0u8; X86_64FpState::FXSAVE_SIZE];
    for (i, pair) in task_fp.vregs.iter().enumerate() {
        let off = i * 16;
        raw[off..off + 8].copy_from_slice(&pair[0].to_le_bytes());
        raw[off + 8..off + 16].copy_from_slice(&pair[1].to_le_bytes());
    }
    X86_64FpState::from_le_bytes(&raw)
}

/// Load a task's x86-64 general registers from `TaskTables`.
#[inline]
pub fn load_x86_64_general_regs(tasks: &TaskTables, owner: &PrivateOwner<Task>) -> X86_64Regs {
    task_general_regs_to_x86_64(tasks.general_regs(owner))
}

/// Store a task's x86-64 general registers into `TaskTables`.
#[inline]
pub fn store_x86_64_general_regs(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    regs: X86_64Regs,
) {
    *tasks.general_regs_mut(owner) = x86_64_to_task_general_regs(regs);
}

/// Load a task's x86-64 FXSAVE floating-point state from `TaskTables`.
#[inline]
pub fn load_x86_64_fp_state(tasks: &TaskTables, owner: &PrivateOwner<Task>) -> X86_64FpState {
    task_fp_to_x86_64_fp(tasks.fp_state(owner))
}

/// Store a task's x86-64 FXSAVE floating-point state into `TaskTables`.
#[inline]
pub fn store_x86_64_fp_state(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    fp: X86_64FpState,
) {
    *tasks.fp_state_mut(owner) = x86_64_fp_to_task_fp(&fp);
}

/// Load both x86-64 general registers and FXSAVE floating-point state from `TaskTables`.
#[inline]
pub fn load_x86_64_regs(
    tasks: &TaskTables,
    owner: &PrivateOwner<Task>,
) -> (X86_64Regs, X86_64FpState) {
    (
        load_x86_64_general_regs(tasks, owner),
        load_x86_64_fp_state(tasks, owner),
    )
}

/// Store both x86-64 general registers and FXSAVE floating-point state into `TaskTables`.
#[inline]
pub fn store_x86_64_regs(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    regs: X86_64Regs,
    fp: X86_64FpState,
) {
    store_x86_64_general_regs(tasks, owner, regs);
    store_x86_64_fp_state(tasks, owner, fp);
}

/// Read the task's x86-64 `fs_base` register (`tpidr_el0` slot).
#[inline]
pub fn x86_64_fs_base(tasks: &TaskTables, owner: &PrivateOwner<Task>) -> u64 {
    tasks.general_regs(owner).tpidr_el0
}

/// Update the task's x86-64 `fs_base` register and clear the `fs` selector.
#[inline]
pub fn set_x86_64_fs_base(tasks: &TaskTables, owner: &mut PrivateOwner<Task>, addr: u64) {
    let g = tasks.general_regs_mut(owner);
    g.tpidr_el0 = addr;
    g.x[20] = 0; // fs selector = 0
}

/// Read the task's x86-64 `gs_base` register.
#[inline]
pub fn x86_64_gs_base(tasks: &TaskTables, owner: &PrivateOwner<Task>) -> u64 {
    tasks.general_regs(owner).x[17]
}

/// Update the task's x86-64 `gs_base` register and clear the `gs` selector.
#[inline]
pub fn set_x86_64_gs_base(tasks: &TaskTables, owner: &mut PrivateOwner<Task>, addr: u64) {
    let g = tasks.general_regs_mut(owner);
    g.x[17] = addr;
    g.x[21] = 0; // gs selector = 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x86_64_general_regs_round_trip_every_field() {
        let regs = X86_64Regs {
            r15: 0x0101_0000_0000_0001,
            r14: 0x0202_0000_0000_0002,
            r13: 0x0303_0000_0000_0003,
            r12: 0x0404_0000_0000_0004,
            rbp: 0x0505_0000_0000_0005,
            rbx: 0x0606_0000_0000_0006,
            r11: 0x0707_0000_0000_0007,
            r10: 0x0808_0000_0000_0008,
            r9: 0x0909_0000_0000_0009,
            r8: 0x0a0a_0000_0000_000a,
            rax: 0x0b0b_0000_0000_000b,
            rcx: 0x0c0c_0000_0000_000c,
            rdx: 0x0d0d_0000_0000_000d,
            rsi: 0x0e0e_0000_0000_000e,
            rdi: 0x0f0f_0000_0000_000f,
            orig_rax: 0x1010_0000_0000_0010,
            rip: 0x0000_0000_0040_1234,
            cs: 0x33,
            eflags: 0x0000_0000_0000_0246,
            rsp: 0x0000_7eff_feff_f800,
            ss: 0x2b,
            fs_base: 0x0000_7efe_1234_5678,
            gs_base: 0x0000_7efe_8765_4321,
            ds: 0x11,
            es: 0x22,
            fs: 0x33,
            gs: 0x44,
        };
        let encoded = x86_64_to_task_general_regs(regs);
        assert_eq!(encoded.x[0], regs.rax);
        assert_eq!(encoded.sp, regs.rsp);
        assert_eq!(encoded.pc, regs.rip);
        assert_eq!(encoded.pstate, regs.eflags);
        assert_eq!(encoded.tpidr_el0, regs.fs_base);
        assert_eq!(encoded.orig_x0, regs.orig_rax);

        let decoded = task_general_regs_to_x86_64(&encoded);
        assert_eq!(decoded, regs);
    }

    #[test]
    fn x86_64_fp_state_round_trip_and_zero_default() {
        // Fresh zeroed TaskFpState decodes to architectural x86-64 default_user().
        let zeroed = TaskFpState::default();
        assert_eq!(task_fp_to_x86_64_fp(&zeroed), X86_64FpState::default_user());

        // Explicitly stored all-zero FpState preserves zeros because of X86_64_FP_TAG.
        let explicit_zero = X86_64FpState::default();
        let encoded_zero = x86_64_fp_to_task_fp(&explicit_zero);
        assert_eq!(task_fp_to_x86_64_fp(&encoded_zero), explicit_zero);

        // Non-trivial FXSAVE state round-trips bit-for-bit.
        let mut fp = X86_64FpState::default_user();
        fp.fsw = 0x1234;
        fp.ftw = 0x00ff;
        fp.fop = 0x0555;
        fp.rip = 0x0040_1000;
        fp.rdp = 0x0050_2000;
        fp.mxcsr = 0x1f81;
        for (i, slot) in fp.st_space.iter_mut().enumerate() {
            *slot = [0x1000 + i as u64, 0x2000 + i as u64];
        }
        for (i, slot) in fp.xmm_space.iter_mut().enumerate() {
            *slot = [0xaaaa_0000 + i as u64, 0xbbbb_0000 + i as u64];
        }
        let encoded = x86_64_fp_to_task_fp(&fp);
        assert_eq!(task_fp_to_x86_64_fp(&encoded), fp);
    }
}
