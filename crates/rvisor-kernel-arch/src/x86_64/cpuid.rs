//! Guest-observable x86-64 CPU feature descriptor ([`CpuFeatures`]) and
//! Ring-3 CPUID allowlist ([`cpuid_guest`]).

use super::{XFEATURE_MASK_AVX512, XFEATURE_MASK_YMM};

/// Guest-observable x86-64 CPU feature descriptor recorded in scheduling shape classes and snapshots.
///
/// Captures the CPUID feature leaves, XCR0 feature mask, physical/virtual address
/// widths, and `CLFLUSH` line size with zero implicit padding bytes (72 bytes total).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct CpuFeatures {
    /// 12-byte CPUID leaf 0 vendor string (e.g. `b"AuthenticAMD"` or `b"GenuineIntel"`).
    pub vendor_id: [u8; 12],
    /// CPUID leaf 1 ECX feature bits (SSE3, PCLMULQDQ, SSSE3, FMA, SSE4.1/4.2, POPCNT, AES, XSAVE, AVX, F16C, RDRAND).
    pub leaf1_ecx: u32,
    /// CPUID leaf 1 EDX feature bits (FPU, TSC, MSR, PAE, CX8, CMOV, CLFSH, MMX, FXSR, SSE, SSE2).
    pub leaf1_edx: u32,
    /// CPUID leaf 7 subleaf 0 EBX feature bits (FSGSBASE, BMI1, AVX2, BMI2, ERMS, INVPCID, RDSEED, ADX, CLFLUSHOPT, SHA, AVX512F...).
    pub leaf7_ebx: u32,
    /// CPUID leaf 7 subleaf 0 ECX feature bits (AVX512VBMI, UMIP, PKU, VAES, VPCLMULQDQ, AVX512VNNI, RDPID...).
    pub leaf7_ecx: u32,
    /// CPUID leaf 7 subleaf 0 EDX feature bits.
    pub leaf7_edx: u32,
    /// CPUID leaf 7 subleaf 1 EAX feature bits (AVX-VNNI, AVX512-BF16...).
    pub leaf7_1_eax: u32,
    /// CPUID extended leaf `0x8000_0001` ECX feature bits (LAHF_LM, ABM, SSE4A, PREFETCHW...).
    pub ext_leaf1_ecx: u32,
    /// CPUID extended leaf `0x8000_0001` EDX feature bits (SYSCALL, NX, PDPE1GB, RDTSCP, LM).
    pub ext_leaf1_edx: u32,
    /// Guest-visible physical address width (`CPUID 0x8000_0008 EAX[7:0]`).
    pub phys_addr_bits: u8,
    /// Guest-visible linear/virtual address width (`CPUID 0x8000_0008 EAX[15:8]`).
    pub virt_addr_bits: u8,
    /// `CLFLUSH` line size in 8-byte units (`CPUID 1 EBX[15:8]`, typically `8` = 64 bytes).
    pub clflush_size: u8,
    /// Explicit alignment padding byte (must stay zero).
    pub _pad: u8,
    /// Enabled XSAVE state component mask (`XCR0`).
    pub xcr0: u64,
    /// Explicit reserved space for future CPUID extensions (must stay zero).
    pub reserved: [u64; 2],
}

/// Ring-3 guest-visible x86-64 CPUID feature bit masks and `XCR0` component mask.
///
/// Allowlist applied by [`CpuFeatures::guest_view`] so scheduling fingerprints
/// and snapshot compatibility baselines include only unprivileged ISA features
/// and exclude supervisor, privileged, hypervisor, and unmanaged state bits
/// (such as VMX, SMX, X2APIC, HYPERVISOR, APIC, MTRR, PAT, SGX, SMEP, SMAP,
/// INVPCID, MPX, UMIP, PKU, OSPKE, PKS, LA57, AMX, MD_CLEAR, IBRS/IBPB, STIBP,
/// SSBD, and SVM).
pub mod cpuid_guest {
    use crate::x86_64::{
        XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_YMM,
        XFEATURE_MASK_ZMM_HI256,
    };

    /// `CPUID(1).ECX` bit 27 (`OSXSAVE`): OS has enabled `XSETBV`/`XGETBV` and `XCR0`.
    pub const LEAF1_ECX_OSXSAVE: u32 = 1 << 27;
    /// `CPUID(1).ECX` bit 28 (`AVX`): 256-bit AVX instruction set.
    pub const LEAF1_ECX_AVX: u32 = 1 << 28;

    /// Ring-3 guest-visible bits of `CPUID(1).ECX`:
    /// SSE3 (0), PCLMULQDQ (1), SSSE3 (9), FMA (12), CX16 (13), SSE4.1 (19),
    /// SSE4.2 (20), MOVBE (22), POPCNT (23), AES (25), XSAVE (26), OSXSAVE (27),
    /// AVX (28), F16C (29), RDRAND (30).
    pub const LEAF1_ECX: u32 = (1 << 0)
        | (1 << 1)
        | (1 << 9)
        | (1 << 12)
        | (1 << 13)
        | (1 << 19)
        | (1 << 20)
        | (1 << 22)
        | (1 << 23)
        | (1 << 25)
        | (1 << 26)
        | LEAF1_ECX_OSXSAVE
        | LEAF1_ECX_AVX
        | (1 << 29)
        | (1 << 30);

    /// Ring-3 guest-visible bits of `CPUID(1).EDX`:
    /// FPU (0), TSC (4), CX8 (8), CMOV (15), CLFSH (19), MMX (23), FXSR (24),
    /// SSE (25), SSE2 (26).
    pub const LEAF1_EDX: u32 = (1 << 0)
        | (1 << 4)
        | (1 << 8)
        | (1 << 15)
        | (1 << 19)
        | (1 << 23)
        | (1 << 24)
        | (1 << 25)
        | (1 << 26);

    /// Ring-3 guest-visible bits of `CPUID(7, 0).EBX`:
    /// FSGSBASE (0), BMI1 (3), HLE (4), AVX2 (5), BMI2 (8), ERMS (9), RTM (11),
    /// AVX512F (16), AVX512DQ (17), RDSEED (18), ADX (19), AVX512_IFMA (21),
    /// CLFLUSHOPT (23), CLWB (24), AVX512PF (26), AVX512ER (27), AVX512CD (28),
    /// SHA (29), AVX512BW (30), AVX512VL (31).
    pub const LEAF7_EBX: u32 = (1 << 0)
        | (1 << 3)
        | (1 << 4)
        | (1 << 5)
        | (1 << 8)
        | (1 << 9)
        | (1 << 11)
        | (1 << 16)
        | (1 << 17)
        | (1 << 18)
        | (1 << 19)
        | (1 << 21)
        | (1 << 23)
        | (1 << 24)
        | (1 << 26)
        | (1 << 27)
        | (1 << 28)
        | (1 << 29)
        | (1 << 30)
        | (1 << 31);

    /// Ring-3 guest-visible bits of `CPUID(7, 0).ECX`:
    /// PREFETCHWT1 (0), AVX512_VBMI (1), AVX512_VBMI2 (6), GFNI (8), VAES (9),
    /// VPCLMULQDQ (10), AVX512_VNNI (11), AVX512_BITALG (12),
    /// AVX512_VPOPCNTDQ (14), RDPID (22), CLDEMOTE (25), MOVDIRI (27),
    /// MOVDIR64B (28).
    pub const LEAF7_ECX: u32 = (1 << 0)
        | (1 << 1)
        | (1 << 6)
        | (1 << 8)
        | (1 << 9)
        | (1 << 10)
        | (1 << 11)
        | (1 << 12)
        | (1 << 14)
        | (1 << 22)
        | (1 << 25)
        | (1 << 27)
        | (1 << 28);

    /// Ring-3 guest-visible bits of `CPUID(7, 0).EDX`:
    /// AVX512_4VNNIW (2), AVX512_4FMAPS (3), FSRM (4), AVX512_VP2INTERSECT (8),
    /// SERIALIZE (14), AVX512_FP16 (23).
    pub const LEAF7_EDX: u32 = (1 << 2) | (1 << 3) | (1 << 4) | (1 << 8) | (1 << 14) | (1 << 23);

    /// Ring-3 guest-visible bits of `CPUID(7, 1).EAX`:
    /// SHA512 (0), SM3 (1), SM4 (2), RAO_INT (3), AVX_VNNI (4), AVX512_BF16 (5),
    /// CMPCCXADD (7), FZRM (10), FSRS (11), FSRC (12), AVX_IFMA (23).
    pub const LEAF7_1_EAX: u32 = (1 << 0)
        | (1 << 1)
        | (1 << 2)
        | (1 << 3)
        | (1 << 4)
        | (1 << 5)
        | (1 << 7)
        | (1 << 10)
        | (1 << 11)
        | (1 << 12)
        | (1 << 23);

    /// Ring-3 guest-visible bits of `CPUID(0x8000_0001).ECX`:
    /// LAHF_LM (0), ABM (5), SSE4A (6), MISALIGNSSE (7), PREFETCHW (8),
    /// XOP (11), FMA4 (16), TBM (21).
    pub const EXT_LEAF1_ECX: u32 =
        (1 << 0) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 11) | (1 << 16) | (1 << 21);

    /// Ring-3 guest-visible bits of `CPUID(0x8000_0001).EDX`:
    /// SYSCALL (11), NX (20), RDTSCP (27), LM (29).
    pub const EXT_LEAF1_EDX: u32 = (1 << 11) | (1 << 20) | (1 << 27) | (1 << 29);

    /// Ring-3 guest-visible `XCR0` component bits:
    /// x87 + SSE (`FPSSE`), AVX (`YMM`), and AVX-512 (`OPMASK | ZMM_HI256 | HI16_ZMM`).
    pub const XCR0: u64 = XFEATURE_MASK_FPSSE
        | XFEATURE_MASK_YMM
        | XFEATURE_MASK_OPMASK
        | XFEATURE_MASK_ZMM_HI256
        | XFEATURE_MASK_HI16_ZMM;

    /// Dependent CPUID bits cleared when AVX (`YMM`) is unavailable.
    pub(crate) const LEAF1_ECX_AVX_DEPS: u32 = (1 << 12) | (1 << 28) | (1 << 29);
    pub(crate) const LEAF7_EBX_AVX_DEPS: u32 = 1 << 5;
    pub(crate) const LEAF7_ECX_AVX_DEPS: u32 = (1 << 9) | (1 << 10);
    pub(crate) const LEAF7_1_EAX_AVX_DEPS: u32 = (1 << 4) | (1 << 23);
    pub(crate) const EXT_LEAF1_ECX_AVX_DEPS: u32 = (1 << 11) | (1 << 16);

    /// Dependent CPUID bits cleared when AVX-512 (`OPMASK | ZMM_HI256 | HI16_ZMM`) is unavailable.
    pub(crate) const LEAF7_EBX_AVX512F: u32 = 1 << 16;
    pub(crate) const LEAF7_EBX_AVX512_DEPS: u32 = (1 << 16)
        | (1 << 17)
        | (1 << 21)
        | (1 << 26)
        | (1 << 27)
        | (1 << 28)
        | (1 << 30)
        | (1 << 31);
    pub(crate) const LEAF7_ECX_AVX512_DEPS: u32 =
        (1 << 1) | (1 << 6) | (1 << 11) | (1 << 12) | (1 << 14);
    pub(crate) const LEAF7_EDX_AVX512_DEPS: u32 = (1 << 2) | (1 << 3) | (1 << 8) | (1 << 23);
    pub(crate) const LEAF7_1_EAX_AVX512_DEPS: u32 = 1 << 5;
}

impl CpuFeatures {
    /// Returns `true` if a host exposing `self` satisfies all feature bits,
    /// XCR0 components, and geometry required by `baseline`.
    pub const fn is_superset_of(&self, baseline: &Self) -> bool {
        (self.leaf1_ecx & baseline.leaf1_ecx) == baseline.leaf1_ecx
            && (self.leaf1_edx & baseline.leaf1_edx) == baseline.leaf1_edx
            && (self.leaf7_ebx & baseline.leaf7_ebx) == baseline.leaf7_ebx
            && (self.leaf7_ecx & baseline.leaf7_ecx) == baseline.leaf7_ecx
            && (self.leaf7_edx & baseline.leaf7_edx) == baseline.leaf7_edx
            && (self.leaf7_1_eax & baseline.leaf7_1_eax) == baseline.leaf7_1_eax
            && (self.ext_leaf1_ecx & baseline.ext_leaf1_ecx) == baseline.ext_leaf1_ecx
            && (self.ext_leaf1_edx & baseline.ext_leaf1_edx) == baseline.ext_leaf1_edx
            && (self.xcr0 & baseline.xcr0) == baseline.xcr0
            && (self.reserved[0] & baseline.reserved[0]) == baseline.reserved[0]
            && (self.reserved[1] & baseline.reserved[1]) == baseline.reserved[1]
            && (baseline.clflush_size == 0 || self.clflush_size == baseline.clflush_size)
            && self.virt_addr_bits >= baseline.virt_addr_bits
            && self.phys_addr_bits >= baseline.phys_addr_bits
    }

    /// Return the normalized Ring-3 guest-visible CPU feature view for `self`.
    ///
    /// Applies the [`cpuid_guest`] allowlist to every CPUID leaf and `XCR0`,
    /// clears `vendor_id`, `_pad`, and `reserved` for deterministic hashing,
    /// enforces architectural `OSXSAVE`/`AVX`/`AVX-512` `XCR0` consistency,
    /// and preserves `clflush_size`, `phys_addr_bits`, and `virt_addr_bits`.
    ///
    /// This projection is idempotent (`f.guest_view().guest_view() == f.guest_view()`)
    /// and always satisfied by its source (`f.is_superset_of(&f.guest_view())`).
    pub const fn guest_view(&self) -> Self {
        let mut leaf1_ecx = self.leaf1_ecx & cpuid_guest::LEAF1_ECX;
        let leaf1_edx = self.leaf1_edx & cpuid_guest::LEAF1_EDX;
        let mut leaf7_ebx = self.leaf7_ebx & cpuid_guest::LEAF7_EBX;
        let mut leaf7_ecx = self.leaf7_ecx & cpuid_guest::LEAF7_ECX;
        let mut leaf7_edx = self.leaf7_edx & cpuid_guest::LEAF7_EDX;
        let mut leaf7_1_eax = self.leaf7_1_eax & cpuid_guest::LEAF7_1_EAX;
        let mut ext_leaf1_ecx = self.ext_leaf1_ecx & cpuid_guest::EXT_LEAF1_ECX;
        let ext_leaf1_edx = self.ext_leaf1_edx & cpuid_guest::EXT_LEAF1_EDX;

        let mut xcr0 = if (leaf1_ecx & cpuid_guest::LEAF1_ECX_OSXSAVE) == 0 {
            0
        } else {
            self.xcr0 & cpuid_guest::XCR0
        };
        let has_avx =
            (xcr0 & XFEATURE_MASK_YMM) != 0 && (leaf1_ecx & cpuid_guest::LEAF1_ECX_AVX) != 0;
        if !has_avx {
            xcr0 &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
            leaf1_ecx &= !cpuid_guest::LEAF1_ECX_AVX_DEPS;
            leaf7_ebx &= !cpuid_guest::LEAF7_EBX_AVX_DEPS;
            leaf7_ecx &= !cpuid_guest::LEAF7_ECX_AVX_DEPS;
            leaf7_1_eax &= !cpuid_guest::LEAF7_1_EAX_AVX_DEPS;
            ext_leaf1_ecx &= !cpuid_guest::EXT_LEAF1_ECX_AVX_DEPS;
        }
        let has_avx512 = has_avx
            && (leaf7_ebx & cpuid_guest::LEAF7_EBX_AVX512F) != 0
            && (xcr0 & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512;
        if !has_avx512 {
            xcr0 &= !XFEATURE_MASK_AVX512;
            leaf7_ebx &= !cpuid_guest::LEAF7_EBX_AVX512_DEPS;
            leaf7_ecx &= !cpuid_guest::LEAF7_ECX_AVX512_DEPS;
            leaf7_edx &= !cpuid_guest::LEAF7_EDX_AVX512_DEPS;
            leaf7_1_eax &= !cpuid_guest::LEAF7_1_EAX_AVX512_DEPS;
        }

        Self {
            vendor_id: [0; 12],
            leaf1_ecx,
            leaf1_edx,
            leaf7_ebx,
            leaf7_ecx,
            leaf7_edx,
            leaf7_1_eax,
            ext_leaf1_ecx,
            ext_leaf1_edx,
            phys_addr_bits: self.phys_addr_bits,
            virt_addr_bits: self.virt_addr_bits,
            clflush_size: self.clflush_size,
            _pad: 0,
            xcr0,
            reserved: [0; 2],
        }
    }
}

#[cfg(test)]
#[path = "cpuid_test.rs"]
mod tests;
