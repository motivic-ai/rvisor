//! Zero-padding [`Plain`](rvisor_kernel_table::Plain) guest CPU register and
//! separate FP-state columns for [`Task`](rvisor_kernel_core::kind::Task).
//!
//! Per Issue #20, floating-point / SIMD register state (`TaskFpState`) is stored
//! in its own `PrivateColumn` separate from general-purpose registers
//! (`TaskGeneralRegs`), keeping the hot general-register column compact and
//! cleanly supporting multi-kilobyte x86-64 XSAVE state alongside arm64 NEON.

use rvisor_kernel_arch::arm64::{FpState, GeneralRegs, Regs, UserPtRegs};
use rvisor_kernel_table::define_plain;

define_plain! {
    /// Zero-padding plain column payload for arm64 general-purpose registers,
    /// `sp`, `pc`, `pstate`, `tpidr_el0`, and `orig_x0` (288 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct TaskGeneralRegs {
        pub x: [u64; 31],
        pub sp: u64,
        pub pc: u64,
        pub pstate: u64,
        pub tpidr_el0: u64,
        pub orig_x0: u64,
    }
}

const _: () = {
    assert!(core::mem::size_of::<TaskGeneralRegs>() == 288);
    assert!(<TaskGeneralRegs as rvisor_kernel_table::Plain>::PLAIN_SIZE == 288);
};

impl TaskGeneralRegs {
    /// Convert from `rvisor_kernel_arch::arm64::GeneralRegs`.
    #[inline]
    pub const fn from_arch(g: GeneralRegs) -> Self {
        Self {
            x: g.pt.x,
            sp: g.pt.sp,
            pc: g.pt.pc,
            pstate: g.pt.pstate,
            tpidr_el0: g.tpidr_el0,
            orig_x0: g.orig_x0,
        }
    }

    /// Convert into `rvisor_kernel_arch::arm64::GeneralRegs`.
    #[inline]
    pub const fn to_arch(self) -> GeneralRegs {
        GeneralRegs {
            pt: UserPtRegs {
                x: self.x,
                sp: self.sp,
                pc: self.pc,
                pstate: self.pstate,
            },
            tpidr_el0: self.tpidr_el0,
            orig_x0: self.orig_x0,
        }
    }

    /// Snapshot `x0` into `orig_x0` on syscall entry for restart.
    #[inline]
    pub fn save_orig_x0(&mut self) {
        self.orig_x0 = self.x[0];
    }

    /// Rewind `pc` by one arm64 `svc #0` instruction (4 bytes) and restore `x0`
    /// from `orig_x0`.
    #[inline]
    pub fn prepare_syscall_restart(&mut self) {
        self.pc = self
            .pc
            .wrapping_sub(rvisor_kernel_arch::arm64::SYSCALL_INSN_LEN);
        self.x[0] = self.orig_x0;
    }
}

impl From<GeneralRegs> for TaskGeneralRegs {
    #[inline]
    fn from(value: GeneralRegs) -> Self {
        Self::from_arch(value)
    }
}

impl From<TaskGeneralRegs> for GeneralRegs {
    #[inline]
    fn from(value: TaskGeneralRegs) -> Self {
        value.to_arch()
    }
}

define_plain! {
    /// Zero-padding plain column payload for arm64 NEON/FP state (528 bytes),
    /// stored in its own `PrivateColumn` separate from [`TaskGeneralRegs`].
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct TaskFpState {
        /// 32 × 128-bit SIMD/FP registers (`v0..=v31`) as `[low64, high64]`.
        pub vregs: [[u64; 2]; 32],
        /// Floating-point status register (`FPSR`).
        pub fpsr: u32,
        /// Floating-point control register (`FPCR`).
        pub fpcr: u32,
        /// Explicit zeroed tail matching `rvisor_kernel_arch::arm64::FpState`.
        pub reserved: [u32; 2],
    }
}

const _: () = {
    assert!(core::mem::size_of::<TaskFpState>() == 528);
    assert!(<TaskFpState as rvisor_kernel_table::Plain>::PLAIN_SIZE == 528);
};

impl TaskFpState {
    /// Convert from `rvisor_kernel_arch::arm64::FpState`.
    #[inline]
    pub const fn from_arch(fp: FpState) -> Self {
        Self {
            vregs: fp.vregs,
            fpsr: fp.fpsr,
            fpcr: fp.fpcr,
            reserved: fp._reserved,
        }
    }

    /// Convert into `rvisor_kernel_arch::arm64::FpState`.
    #[inline]
    pub const fn to_arch(self) -> FpState {
        FpState {
            vregs: self.vregs,
            fpsr: self.fpsr,
            fpcr: self.fpcr,
            _reserved: self.reserved,
        }
    }
}

impl From<FpState> for TaskFpState {
    #[inline]
    fn from(value: FpState) -> Self {
        Self::from_arch(value)
    }
}

impl From<TaskFpState> for FpState {
    #[inline]
    fn from(value: TaskFpState) -> Self {
        value.to_arch()
    }
}

/// Assemble architecture `(Regs, FpState)` values from separate general and FP columns.
#[inline]
pub const fn combine_regs(general: TaskGeneralRegs, fp: TaskFpState) -> (Regs, FpState) {
    (general.to_arch(), fp.to_arch())
}

/// Convert architecture `(Regs, FpState)` values into separate general and FP column payloads.
#[inline]
pub const fn split_regs(regs: Regs, fp: FpState) -> (TaskGeneralRegs, TaskFpState) {
    (TaskGeneralRegs::from_arch(regs), TaskFpState::from_arch(fp))
}

/// Minimum allowed byte length of an extended FP/XSAVE tail (`bytes 512..size`):
/// a valid x86-64 XSAVE image beyond FXSAVE always carries at least the 64-byte
/// XSAVE header (`bytes 512..576`, starting with `XSTATE_BV`).
pub const MIN_FP_EXT_TAIL_BYTES: usize = 64;

/// Maximum allowed byte length of an extended FP/XSAVE tail (`bytes 512..size`)
/// carried in [`FpExtState`] and snapshot encodings (64 KiB covers AVX, AVX-512,
/// and future XSAVE components while bounding untrusted snapshot allocations).
pub const MAX_FP_EXT_TAIL_BYTES: usize = 65_536;

/// Extended architecture-specific floating-point state beyond the 528-byte
/// [`TaskFpState`] column (on x86-64: standard-format XSAVE bytes `512..size`
/// plus the `XCR0` `feature_mask` under which the image was captured).
///
/// Stored out-of-line in `TaskTables`' per-task side map so arm64 and
/// FXSAVE-only hosts pay 0 bytes per task while [`TaskFpState`] remains 528 bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FpExtState {
    /// `PlatformCaps::fp_state.feature_mask` (`XCR0`) under which `tail` was captured.
    pub feature_mask: u64,
    /// Raw extended FP state bytes starting at offset 512 of the standard-format
    /// XSAVE image (header at `0..64`, followed by extended components).
    pub tail: Vec<u8>,
}
