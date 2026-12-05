//! Curated x86-64 CPU generation tags, host compatibility checks, and CPUID/MSR
//! sanitization for Vivid KVM machines.
//!
//! # Design (Wave 3A D11: `#1938`, `#2156`, `#3119`)
//! - **Vendor-scoped tags:** Each [`CpuGenTag`] belongs strictly to its hardware
//!   vendor (`GenuineIntel` or `AuthenticAMD`); cross-vendor spoofing is never
//!   attempted.
//! - **Strict subset monotonicity:** Newer tags within a vendor are strict
//!   supersets of older tags (`intel-ice-lake` ⊂ `intel-sapphire-rapids`,
//!   `amd-zen4` ⊂ `amd-zen5`), so a Sapphire Rapids host satisfies both Intel
//!   tags and a Zen 5 host satisfies both AMD tags.
//! - **Deterministic tagged CPUID & MSRs:** Under `Some(tag)`, the generated
//!   guest CPUID table, `MAXPHYADDR`, XSAVE layout, and saved MSR list are
//!   determined exclusively by the tag's allowlist — never by raw host kernel
//!   `KVM_GET_SUPPORTED_CPUID` passthrough — so upgrading the host Linux kernel
//!   preserves the exact `machine_view` bytes and SHA-256 digest.
//! - **Sanitized native host CPUID (`None`):** Even when no tag is selected,
//!   unemulated, volatile, or broken KVM leaves and feature bits (AMX, SGX,
//!   MPX, RDT, PT, LBR, PMU, TSX, CET, PKS, UINTR, PCONFIG, WAITPKG, TME,
//!   LA57, LAM, FRED, AVX10, APX_F, VMX/SMX, SVM, MONITOR/MWAIT, thermal/debug
//!   bits, and KVM async-PF / poll-control / migration-control PV bits) are
//!   stripped and basic leaf `0x0000_0000.EAX` is capped at `<= 0x0d` (`#1938`).

use core::fmt;
use std::collections::BTreeMap;

use rvisor_kernel_arch::x86_64::{
    XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_YMM,
    XFEATURE_MASK_ZMM_HI256, XSTATE_MIN_SIZE,
};
use rvisor_kernel_core::PlatformError;

use super::uapi::{KVM_CPUID_FLAG_SIGNIFIES_INDEX, KvmCpuidEntry2};

/// Hardware CPU vendor for a curated [`CpuGenTag`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum CpuVendor {
    /// Intel (`GenuineIntel`).
    Intel,
    /// AMD (`AuthenticAMD`).
    Amd,
}

impl CpuVendor {
    /// 12-byte CPUID leaf 0 vendor identification string.
    pub const fn vendor_id(self) -> [u8; 12] {
        match self {
            Self::Intel => *b"GenuineIntel",
            Self::Amd => *b"AuthenticAMD",
        }
    }

    /// Decode a [`CpuVendor`] from CPUID leaf `0x0000_0000` (`EBX`, `EDX`, `ECX`).
    pub fn from_leaf0(ebx: u32, edx: u32, ecx: u32) -> Option<Self> {
        let mut id = [0u8; 12];
        id[0..4].copy_from_slice(&ebx.to_le_bytes());
        id[4..8].copy_from_slice(&edx.to_le_bytes());
        id[8..12].copy_from_slice(&ecx.to_le_bytes());
        match &id {
            b"GenuineIntel" => Some(Self::Intel),
            b"AuthenticAMD" => Some(Self::Amd),
            _ => None,
        }
    }

    const fn leaf0_regs(self) -> (u32, u32, u32) {
        let id = self.vendor_id();
        let ebx = u32::from_le_bytes([id[0], id[1], id[2], id[3]]);
        let edx = u32::from_le_bytes([id[4], id[5], id[6], id[7]]);
        let ecx = u32::from_le_bytes([id[8], id[9], id[10], id[11]]);
        (ebx, edx, ecx)
    }
}

/// Vendor-scoped x86-64 CPU generation tag for portable Vivid VM snapshots.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum CpuGenTag {
    /// Intel Xeon Ice Lake baseline (`GenuineIntel`, `MAXPHYADDR=46`).
    IntelIceLake,
    /// Intel Xeon Sapphire Rapids baseline (`GenuineIntel`, `MAXPHYADDR=46`).
    IntelSapphireRapids,
    /// AMD Zen 4 baseline (`AuthenticAMD`, `MAXPHYADDR=48`).
    AmdZen4,
    /// AMD Zen 5 baseline (`AuthenticAMD`, `MAXPHYADDR=48`).
    AmdZen5,
}

impl CpuGenTag {
    /// All defined x86-64 CPU generation tags in canonical order.
    pub const ALL: [Self; 4] = [
        Self::IntelIceLake,
        Self::IntelSapphireRapids,
        Self::AmdZen4,
        Self::AmdZen5,
    ];

    /// Canonical wire/CLI name for this tag.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IntelIceLake => "intel-ice-lake",
            Self::IntelSapphireRapids => "intel-sapphire-rapids",
            Self::AmdZen4 => "amd-zen4",
            Self::AmdZen5 => "amd-zen5",
        }
    }

    /// Parse a canonical tag name.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "intel-ice-lake" => Some(Self::IntelIceLake),
            "intel-sapphire-rapids" => Some(Self::IntelSapphireRapids),
            "amd-zen4" => Some(Self::AmdZen4),
            "amd-zen5" => Some(Self::AmdZen5),
            _ => None,
        }
    }

    /// Hardware CPU vendor required by this tag.
    pub const fn vendor(self) -> CpuVendor {
        match self {
            Self::IntelIceLake | Self::IntelSapphireRapids => CpuVendor::Intel,
            Self::AmdZen4 | Self::AmdZen5 => CpuVendor::Amd,
        }
    }

    /// Guest physical address width (`CPUID.80000008H:EAX[7:0]`) exposed by this tag.
    pub const fn max_phys_addr_bits(self) -> u8 {
        match self {
            Self::IntelIceLake | Self::IntelSapphireRapids => 46,
            Self::AmdZen4 | Self::AmdZen5 => 48,
        }
    }

    /// Compact non-zero wire discriminant for `X86_64VmConfig` encoding.
    pub(super) const fn wire_id(self) -> u8 {
        match self {
            Self::IntelIceLake => 1,
            Self::IntelSapphireRapids => 2,
            Self::AmdZen4 => 3,
            Self::AmdZen5 => 4,
        }
    }

    /// Decode a wire discriminant back into a [`CpuGenTag`].
    pub(super) const fn from_wire_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::IntelIceLake),
            2 => Some(Self::IntelSapphireRapids),
            3 => Some(Self::AmdZen4),
            4 => Some(Self::AmdZen5),
            _ => None,
        }
    }

    const fn profile(self) -> &'static TagProfile {
        match self {
            Self::IntelIceLake => &PROFILE_INTEL_ICE_LAKE,
            Self::IntelSapphireRapids => &PROFILE_INTEL_SAPPHIRE_RAPIDS,
            Self::AmdZen4 => &PROFILE_AMD_ZEN4,
            Self::AmdZen5 => &PROFILE_AMD_ZEN5,
        }
    }
}

impl fmt::Display for CpuGenTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// CPUID bit definitions
// ---------------------------------------------------------------------------

// Leaf 0x0000_0001 ECX
const L1_ECX_SSE3: u32 = 1 << 0;
const L1_ECX_PCLMULQDQ: u32 = 1 << 1;
const L1_ECX_DTES64: u32 = 1 << 2;
const L1_ECX_MONITOR: u32 = 1 << 3;
const L1_ECX_DS_CPL: u32 = 1 << 4;
const L1_ECX_VMX: u32 = 1 << 5;
const L1_ECX_SMX: u32 = 1 << 6;
const L1_ECX_EST: u32 = 1 << 7;
const L1_ECX_TM2: u32 = 1 << 8;
const L1_ECX_SSSE3: u32 = 1 << 9;
const L1_ECX_CNXT_ID: u32 = 1 << 10;
const L1_ECX_SDBG: u32 = 1 << 11;
const L1_ECX_FMA: u32 = 1 << 12;
const L1_ECX_CX16: u32 = 1 << 13;
const L1_ECX_XTPR: u32 = 1 << 14;
const L1_ECX_PDCM: u32 = 1 << 15;
const L1_ECX_PCID: u32 = 1 << 17;
const L1_ECX_DCA: u32 = 1 << 18;
const L1_ECX_SSE4_1: u32 = 1 << 19;
const L1_ECX_SSE4_2: u32 = 1 << 20;
const L1_ECX_X2APIC: u32 = 1 << 21;
const L1_ECX_MOVBE: u32 = 1 << 22;
const L1_ECX_POPCNT: u32 = 1 << 23;
const L1_ECX_AES: u32 = 1 << 25;
const L1_ECX_XSAVE: u32 = 1 << 26;
const L1_ECX_AVX: u32 = 1 << 28;
const L1_ECX_F16C: u32 = 1 << 29;
const L1_ECX_RDRAND: u32 = 1 << 30;
pub(super) const CPUID_1_ECX_HYPERVISOR: u32 = 1 << 31;

const L1_ECX_STRIP: u32 = L1_ECX_DTES64
    | L1_ECX_MONITOR
    | L1_ECX_DS_CPL
    | L1_ECX_VMX
    | L1_ECX_SMX
    | L1_ECX_EST
    | L1_ECX_TM2
    | L1_ECX_CNXT_ID
    | L1_ECX_SDBG
    | L1_ECX_XTPR
    | L1_ECX_PDCM
    | L1_ECX_DCA;

// Leaf 0x0000_0001 EDX
const L1_EDX_FPU: u32 = 1 << 0;
const L1_EDX_VME: u32 = 1 << 1;
const L1_EDX_DE: u32 = 1 << 2;
const L1_EDX_PSE: u32 = 1 << 3;
const L1_EDX_TSC: u32 = 1 << 4;
const L1_EDX_MSR: u32 = 1 << 5;
const L1_EDX_PAE: u32 = 1 << 6;
const L1_EDX_MCE: u32 = 1 << 7;
const L1_EDX_CX8: u32 = 1 << 8;
const L1_EDX_APIC: u32 = 1 << 9;
const L1_EDX_SEP: u32 = 1 << 11;
const L1_EDX_MTRR: u32 = 1 << 12;
const L1_EDX_PGE: u32 = 1 << 13;
const L1_EDX_MCA: u32 = 1 << 14;
const L1_EDX_CMOV: u32 = 1 << 15;
const L1_EDX_PAT: u32 = 1 << 16;
const L1_EDX_PSE36: u32 = 1 << 17;
const L1_EDX_CLFLUSH: u32 = 1 << 19;
const L1_EDX_DS: u32 = 1 << 21;
const L1_EDX_ACPI: u32 = 1 << 22;
const L1_EDX_MMX: u32 = 1 << 23;
const L1_EDX_FXSR: u32 = 1 << 24;
const L1_EDX_SSE: u32 = 1 << 25;
const L1_EDX_SSE2: u32 = 1 << 26;
const L1_EDX_TM: u32 = 1 << 29;
const L1_EDX_PBE: u32 = 1 << 31;

const L1_EDX_STRIP: u32 = L1_EDX_DS | L1_EDX_ACPI | L1_EDX_TM | L1_EDX_PBE;

const L1_EDX_BASE: u32 = L1_EDX_FPU
    | L1_EDX_VME
    | L1_EDX_DE
    | L1_EDX_PSE
    | L1_EDX_TSC
    | L1_EDX_MSR
    | L1_EDX_PAE
    | L1_EDX_MCE
    | L1_EDX_CX8
    | L1_EDX_APIC
    | L1_EDX_SEP
    | L1_EDX_MTRR
    | L1_EDX_PGE
    | L1_EDX_MCA
    | L1_EDX_CMOV
    | L1_EDX_PAT
    | L1_EDX_PSE36
    | L1_EDX_CLFLUSH
    | L1_EDX_MMX
    | L1_EDX_FXSR
    | L1_EDX_SSE
    | L1_EDX_SSE2;

const L1_ECX_COMMON: u32 = L1_ECX_SSE3
    | L1_ECX_PCLMULQDQ
    | L1_ECX_SSSE3
    | L1_ECX_FMA
    | L1_ECX_CX16
    | L1_ECX_SSE4_1
    | L1_ECX_SSE4_2
    | L1_ECX_X2APIC
    | L1_ECX_MOVBE
    | L1_ECX_POPCNT
    | L1_ECX_AES
    | L1_ECX_XSAVE
    | L1_ECX_AVX
    | L1_ECX_F16C
    | L1_ECX_RDRAND;

// Leaf 0x0000_0007 subleaf 0 EBX
const L7_0_EBX_FSGSBASE: u32 = 1 << 0;
const L7_0_EBX_SGX: u32 = 1 << 2;
const L7_0_EBX_BMI1: u32 = 1 << 3;
const L7_0_EBX_HLE: u32 = 1 << 4;
const L7_0_EBX_AVX2: u32 = 1 << 5;
const L7_0_EBX_SMEP: u32 = 1 << 7;
const L7_0_EBX_BMI2: u32 = 1 << 8;
const L7_0_EBX_ERMS: u32 = 1 << 9;
const L7_0_EBX_INVPCID: u32 = 1 << 10;
const L7_0_EBX_RTM: u32 = 1 << 11;
const L7_0_EBX_RDT_M: u32 = 1 << 12;
const L7_0_EBX_MPX: u32 = 1 << 14;
const L7_0_EBX_RDT_A: u32 = 1 << 15;
const L7_0_EBX_AVX512F: u32 = 1 << 16;
const L7_0_EBX_AVX512DQ: u32 = 1 << 17;
const L7_0_EBX_RDSEED: u32 = 1 << 18;
const L7_0_EBX_ADX: u32 = 1 << 19;
const L7_0_EBX_SMAP: u32 = 1 << 20;
const L7_0_EBX_AVX512_IFMA: u32 = 1 << 21;
const L7_0_EBX_CLFLUSHOPT: u32 = 1 << 23;
const L7_0_EBX_CLWB: u32 = 1 << 24;
const L7_0_EBX_INTEL_PT: u32 = 1 << 25;
const L7_0_EBX_AVX512CD: u32 = 1 << 28;
const L7_0_EBX_SHA_NI: u32 = 1 << 29;
const L7_0_EBX_AVX512BW: u32 = 1 << 30;
const L7_0_EBX_AVX512VL: u32 = 1 << 31;

const L7_0_EBX_STRIP: u32 = L7_0_EBX_SGX
    | L7_0_EBX_HLE
    | L7_0_EBX_RTM
    | L7_0_EBX_RDT_M
    | L7_0_EBX_MPX
    | L7_0_EBX_RDT_A
    | L7_0_EBX_INTEL_PT;

const L7_0_EBX_COMMON: u32 = L7_0_EBX_FSGSBASE
    | L7_0_EBX_BMI1
    | L7_0_EBX_AVX2
    | L7_0_EBX_SMEP
    | L7_0_EBX_BMI2
    | L7_0_EBX_ERMS
    | L7_0_EBX_AVX512F
    | L7_0_EBX_AVX512DQ
    | L7_0_EBX_RDSEED
    | L7_0_EBX_ADX
    | L7_0_EBX_SMAP
    | L7_0_EBX_AVX512_IFMA
    | L7_0_EBX_CLFLUSHOPT
    | L7_0_EBX_CLWB
    | L7_0_EBX_AVX512CD
    | L7_0_EBX_SHA_NI
    | L7_0_EBX_AVX512BW
    | L7_0_EBX_AVX512VL;

// Leaf 0x0000_0007 subleaf 0 ECX
const L7_0_ECX_AVX512_VBMI: u32 = 1 << 1;
const L7_0_ECX_UMIP: u32 = 1 << 2;
const L7_0_ECX_PKU: u32 = 1 << 3;
const L7_0_ECX_WAITPKG: u32 = 1 << 5;
const L7_0_ECX_AVX512_VBMI2: u32 = 1 << 6;
const L7_0_ECX_CET_SS: u32 = 1 << 7;
const L7_0_ECX_GFNI: u32 = 1 << 8;
const L7_0_ECX_VAES: u32 = 1 << 9;
const L7_0_ECX_VPCLMULQDQ: u32 = 1 << 10;
const L7_0_ECX_AVX512_VNNI: u32 = 1 << 11;
const L7_0_ECX_AVX512_BITALG: u32 = 1 << 12;
const L7_0_ECX_TME: u32 = 1 << 13;
const L7_0_ECX_AVX512_VPOPCNTDQ: u32 = 1 << 14;
const L7_0_ECX_LA57: u32 = 1 << 16;
const L7_0_ECX_RDPID: u32 = 1 << 22;
const L7_0_ECX_CLDEMOTE: u32 = 1 << 25;
const L7_0_ECX_MOVDIRI: u32 = 1 << 27;
const L7_0_ECX_MOVDIR64B: u32 = 1 << 28;
const L7_0_ECX_SGX_LC: u32 = 1 << 30;
const L7_0_ECX_PKS: u32 = 1 << 31;

const L7_0_ECX_STRIP: u32 = L7_0_ECX_WAITPKG
    | L7_0_ECX_CET_SS
    | L7_0_ECX_TME
    | L7_0_ECX_LA57
    | L7_0_ECX_SGX_LC
    | L7_0_ECX_PKS;

const L7_0_ECX_COMMON: u32 = L7_0_ECX_AVX512_VBMI
    | L7_0_ECX_UMIP
    | L7_0_ECX_AVX512_VBMI2
    | L7_0_ECX_GFNI
    | L7_0_ECX_VAES
    | L7_0_ECX_VPCLMULQDQ
    | L7_0_ECX_AVX512_VNNI
    | L7_0_ECX_AVX512_BITALG
    | L7_0_ECX_AVX512_VPOPCNTDQ
    | L7_0_ECX_RDPID;

// Leaf 0x0000_0007 subleaf 0 EDX
const L7_0_EDX_FSRM: u32 = 1 << 4;
const L7_0_EDX_UINTR: u32 = 1 << 5;
const L7_0_EDX_RTM_ALWAYS_ABORT: u32 = 1 << 11;
const L7_0_EDX_TSX_FORCE_ABORT: u32 = 1 << 13;
const L7_0_EDX_SERIALIZE: u32 = 1 << 14;
const L7_0_EDX_TSXLDTRK: u32 = 1 << 16;
const L7_0_EDX_PCONFIG: u32 = 1 << 18;
const L7_0_EDX_ARCH_LBR: u32 = 1 << 19;
const L7_0_EDX_CET_IBT: u32 = 1 << 20;
const L7_0_EDX_AMX_BF16: u32 = 1 << 22;
const L7_0_EDX_AVX512_FP16: u32 = 1 << 23;
const L7_0_EDX_AMX_TILE: u32 = 1 << 24;
const L7_0_EDX_AMX_INT8: u32 = 1 << 25;

const L7_0_EDX_STRIP: u32 = L7_0_EDX_UINTR
    | L7_0_EDX_RTM_ALWAYS_ABORT
    | L7_0_EDX_TSX_FORCE_ABORT
    | L7_0_EDX_TSXLDTRK
    | L7_0_EDX_PCONFIG
    | L7_0_EDX_ARCH_LBR
    | L7_0_EDX_CET_IBT
    | L7_0_EDX_AMX_BF16
    | L7_0_EDX_AMX_TILE
    | L7_0_EDX_AMX_INT8;

// Leaf 0x0000_0007 subleaf 1 EAX
const L7_1_EAX_AVX_VNNI: u32 = 1 << 4;
const L7_1_EAX_AVX512_BF16: u32 = 1 << 5;
const L7_1_EAX_FRED: u32 = 1 << 17;
const L7_1_EAX_AMX_FP16: u32 = 1 << 21;
const L7_1_EAX_LAM: u32 = 1 << 26;

const L7_1_EAX_STRIP: u32 = L7_1_EAX_FRED | L7_1_EAX_AMX_FP16 | L7_1_EAX_LAM;

// Leaf 0x0000_0007 subleaf 1 EDX
const L7_1_EDX_AMX_COMPLEX: u32 = 1 << 8;
const L7_1_EDX_AVX10: u32 = 1 << 19;
const L7_1_EDX_APX_F: u32 = 1 << 21;

const L7_1_EDX_STRIP: u32 = L7_1_EDX_AMX_COMPLEX | L7_1_EDX_AVX10 | L7_1_EDX_APX_F;

// Leaf 0x0000_000d (XSAVE)
const XFEATURE_MASK_AVX512: u64 =
    XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;
const XFEATURE_MASK_PKRU: u64 = 1 << 9;
/// XCR0 mask exposed by all curated CPU generation tags (x87, SSE, YMM, AVX-512).
const TAG_XCR0_MASK: u64 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512;
/// Maximum XCR0 mask permitted on sanitized host passthrough (strips MPX bits 3-4, AMX bits 17-18).
const SANITIZED_XCR0_ALLOW: u64 = TAG_XCR0_MASK | XFEATURE_MASK_PKRU;
/// `CPUID.(0xD, 1).EAX` baseline: `XSAVEOPT | XSAVEC | XGETBV_ECX1`.
const L0D_1_EAX_TAG: u32 = (1 << 0) | (1 << 1) | (1 << 2);
/// `CPUID.(0xD, 1).EAX` bit 4 (`XFD`, used by AMX) — stripped.
const L0D_1_EAX_XFD: u32 = 1 << 4;
/// Standard-format XSAVE area byte size for `TAG_XCR0_MASK` (`1664 + 1024`).
const TAG_XSAVE_STD_SIZE: u32 = 2688;
/// Compacted-format XSAVE area byte size for `TAG_XCR0_MASK` (`576 + 256 + 64 + 512 + 1024`).
const TAG_XSAVE_COMPACT_SIZE: u32 = 2432;

// Leaf 0x4000_0001 (KVM paravirt features)
const KVM_FEATURE_CLOCKSOURCE: u32 = 1 << 0;
const KVM_FEATURE_NOP_IO_DELAY: u32 = 1 << 1;
const KVM_FEATURE_CLOCKSOURCE2: u32 = 1 << 3;
const KVM_FEATURE_ASYNC_PF: u32 = 1 << 4;
const KVM_FEATURE_ASYNC_PF_VMEXIT: u32 = 1 << 7;
const KVM_FEATURE_POLL_CONTROL: u32 = 1 << 12;
const KVM_FEATURE_ASYNC_PF_INT: u32 = 1 << 14;
const KVM_FEATURE_MSI_EXT_DEST_ID: u32 = 1 << 15;
const KVM_FEATURE_MIGRATION_CONTROL: u32 = 1 << 17;
const KVM_FEATURE_CLOCKSOURCE_STABLE_BIT: u32 = 1 << 24;

/// Minimal KVM PV features exposed under curated CPU generation tags.
const KVM_PV_TAG_FEATURES: u32 = KVM_FEATURE_CLOCKSOURCE
    | KVM_FEATURE_NOP_IO_DELAY
    | KVM_FEATURE_CLOCKSOURCE2
    | KVM_FEATURE_CLOCKSOURCE_STABLE_BIT;

/// Volatile/unemulated KVM PV features stripped even under native host sanitization.
const KVM_PV_STRIP: u32 = KVM_FEATURE_ASYNC_PF
    | KVM_FEATURE_ASYNC_PF_VMEXIT
    | KVM_FEATURE_POLL_CONTROL
    | KVM_FEATURE_ASYNC_PF_INT
    | KVM_FEATURE_MSI_EXT_DEST_ID
    | KVM_FEATURE_MIGRATION_CONTROL;

// Extended leaf 0x8000_0001 ECX / EDX
const EXT1_ECX_LAHF_LM: u32 = 1 << 0;
const EXT1_ECX_SVM: u32 = 1 << 2;
const EXT1_ECX_ABM: u32 = 1 << 5;
const EXT1_ECX_PREFETCHW: u32 = 1 << 8;
/// AMD extended performance-monitoring feature bits in `CPUID.80000001H:ECX`:
/// `PerfCtrExtCore` (23), `PerfCtrExtNB` (24), and `PerfCtrExtL2I` (28).
const EXT1_ECX_PMU_MASK: u32 = (1 << 23) | (1 << 24) | (1 << 28);
const EXT1_ECX_STRIP: u32 = EXT1_ECX_SVM | EXT1_ECX_PMU_MASK;

const EXT1_ECX_COMMON: u32 = EXT1_ECX_LAHF_LM | EXT1_ECX_ABM | EXT1_ECX_PREFETCHW;

const EXT1_EDX_SYSCALL: u32 = 1 << 11;
const EXT1_EDX_NX: u32 = 1 << 20;
const EXT1_EDX_PDPE1GB: u32 = 1 << 26;
const EXT1_EDX_RDTSCP: u32 = 1 << 27;
const EXT1_EDX_LM: u32 = 1 << 29;

const EXT1_EDX_COMMON: u32 =
    EXT1_EDX_SYSCALL | EXT1_EDX_NX | EXT1_EDX_PDPE1GB | EXT1_EDX_RDTSCP | EXT1_EDX_LM;

const MAX_BASIC_LEAF: u32 = 0x0000_000d;
const MAX_TAG_EXT_LEAF: u32 = 0x8000_0008;
const MAX_VIRT_ADDR_BITS: u8 = 48;

// ---------------------------------------------------------------------------
// Tag profile definitions
// ---------------------------------------------------------------------------

struct TagProfile {
    vendor: CpuVendor,
    /// Canonical `CPUID.01H:EAX` (Family/Model/Stepping).
    signature_eax: u32,
    /// 48-byte NUL-padded brand string for leaves `0x8000_0002..=0x8000_0004`.
    brand: &'static [u8; 48],
    max_phys_bits: u8,
    leaf1_ecx: u32,
    leaf1_edx: u32,
    leaf7_0_ebx: u32,
    leaf7_0_ecx: u32,
    leaf7_0_edx: u32,
    leaf7_1_eax: u32,
    ext1_ecx: u32,
    ext1_edx: u32,
}

const fn pad_brand(s: &[u8]) -> [u8; 48] {
    let mut out = [0u8; 48];
    let mut i = 0;
    while i < s.len() && i < 48 {
        out[i] = s[i];
        i += 1;
    }
    out
}

const BRAND_INTEL_ICE_LAKE: [u8; 48] = pad_brand(b"rvisor Intel Ice Lake");
const BRAND_INTEL_SAPPHIRE_RAPIDS: [u8; 48] = pad_brand(b"rvisor Intel Sapphire Rapids");
const BRAND_AMD_ZEN4: [u8; 48] = pad_brand(b"rvisor AMD Zen 4");
const BRAND_AMD_ZEN5: [u8; 48] = pad_brand(b"rvisor AMD Zen 5");

const PROFILE_INTEL_ICE_LAKE: TagProfile = TagProfile {
    vendor: CpuVendor::Intel,
    // Family 6, Model 0x6A (Ice Lake Xeon), Stepping 6.
    signature_eax: 0x0006_06a6,
    brand: &BRAND_INTEL_ICE_LAKE,
    max_phys_bits: 46,
    leaf1_ecx: L1_ECX_COMMON | L1_ECX_PCID,
    leaf1_edx: L1_EDX_BASE,
    leaf7_0_ebx: L7_0_EBX_COMMON | L7_0_EBX_INVPCID,
    leaf7_0_ecx: L7_0_ECX_COMMON,
    leaf7_0_edx: 0,
    leaf7_1_eax: 0,
    ext1_ecx: EXT1_ECX_COMMON,
    ext1_edx: EXT1_EDX_COMMON,
};

const PROFILE_INTEL_SAPPHIRE_RAPIDS: TagProfile = TagProfile {
    vendor: CpuVendor::Intel,
    // Family 6, Model 0x8F (Sapphire Rapids Xeon), Stepping 8.
    signature_eax: 0x0008_06f8,
    brand: &BRAND_INTEL_SAPPHIRE_RAPIDS,
    max_phys_bits: 46,
    leaf1_ecx: PROFILE_INTEL_ICE_LAKE.leaf1_ecx,
    leaf1_edx: PROFILE_INTEL_ICE_LAKE.leaf1_edx,
    leaf7_0_ebx: PROFILE_INTEL_ICE_LAKE.leaf7_0_ebx,
    leaf7_0_ecx: PROFILE_INTEL_ICE_LAKE.leaf7_0_ecx
        | L7_0_ECX_CLDEMOTE
        | L7_0_ECX_MOVDIRI
        | L7_0_ECX_MOVDIR64B,
    leaf7_0_edx: PROFILE_INTEL_ICE_LAKE.leaf7_0_edx
        | L7_0_EDX_FSRM
        | L7_0_EDX_SERIALIZE
        | L7_0_EDX_AVX512_FP16,
    leaf7_1_eax: PROFILE_INTEL_ICE_LAKE.leaf7_1_eax | L7_1_EAX_AVX_VNNI | L7_1_EAX_AVX512_BF16,
    ext1_ecx: PROFILE_INTEL_ICE_LAKE.ext1_ecx,
    ext1_edx: PROFILE_INTEL_ICE_LAKE.ext1_edx,
};

const PROFILE_AMD_ZEN4: TagProfile = TagProfile {
    vendor: CpuVendor::Amd,
    // Family 0x19 (Zen 4), Model 0x61, Stepping 2.
    signature_eax: 0x00a6_0f12,
    brand: &BRAND_AMD_ZEN4,
    max_phys_bits: 48,
    leaf1_ecx: L1_ECX_COMMON,
    leaf1_edx: L1_EDX_BASE,
    leaf7_0_ebx: L7_0_EBX_COMMON,
    leaf7_0_ecx: L7_0_ECX_COMMON,
    leaf7_0_edx: L7_0_EDX_FSRM,
    leaf7_1_eax: L7_1_EAX_AVX512_BF16,
    ext1_ecx: EXT1_ECX_COMMON,
    ext1_edx: EXT1_EDX_COMMON,
};

const PROFILE_AMD_ZEN5: TagProfile = TagProfile {
    vendor: CpuVendor::Amd,
    // Family 0x1A (Zen 5), Model 0x44, Stepping 0.
    signature_eax: 0x00b4_0f40,
    brand: &BRAND_AMD_ZEN5,
    max_phys_bits: 48,
    leaf1_ecx: PROFILE_AMD_ZEN4.leaf1_ecx,
    leaf1_edx: PROFILE_AMD_ZEN4.leaf1_edx,
    leaf7_0_ebx: PROFILE_AMD_ZEN4.leaf7_0_ebx,
    leaf7_0_ecx: PROFILE_AMD_ZEN4.leaf7_0_ecx | L7_0_ECX_MOVDIRI | L7_0_ECX_MOVDIR64B,
    leaf7_0_edx: PROFILE_AMD_ZEN4.leaf7_0_edx,
    leaf7_1_eax: PROFILE_AMD_ZEN4.leaf7_1_eax | L7_1_EAX_AVX_VNNI,
    ext1_ecx: PROFILE_AMD_ZEN4.ext1_ecx,
    ext1_edx: PROFILE_AMD_ZEN4.ext1_edx,
};

// ---------------------------------------------------------------------------
// Tag compatibility and probing
// ---------------------------------------------------------------------------

fn find_leaf(entries: &[KvmCpuidEntry2], function: u32, index: u32) -> Option<&KvmCpuidEntry2> {
    entries
        .iter()
        .find(|e| e.function == function && e.index == index)
}

fn has_all(actual: u32, required: u32) -> bool {
    (actual & required) == required
}

/// Returns `true` when the host's `KVM_GET_SUPPORTED_CPUID` strictly satisfies
/// every vendor, feature-bit, XCR0, and `MAXPHYADDR` requirement of `tag`.
pub(super) fn host_satisfies_tag(supported: &[KvmCpuidEntry2], tag: CpuGenTag) -> bool {
    let profile = tag.profile();

    let Some(l0) = find_leaf(supported, 0x0000_0000, 0) else {
        return false;
    };
    if CpuVendor::from_leaf0(l0.ebx, l0.edx, l0.ecx) != Some(profile.vendor) {
        return false;
    }

    let Some(l1) = find_leaf(supported, 0x0000_0001, 0) else {
        return false;
    };
    if !has_all(l1.ecx, profile.leaf1_ecx) || !has_all(l1.edx, profile.leaf1_edx) {
        return false;
    }

    let Some(l7_0) = find_leaf(supported, 0x0000_0007, 0) else {
        return false;
    };
    if !has_all(l7_0.ebx, profile.leaf7_0_ebx)
        || !has_all(l7_0.ecx, profile.leaf7_0_ecx)
        || !has_all(l7_0.edx, profile.leaf7_0_edx)
    {
        return false;
    }

    if profile.leaf7_1_eax != 0 {
        let Some(l7_1) = find_leaf(supported, 0x0000_0007, 1) else {
            return false;
        };
        if !has_all(l7_1.eax, profile.leaf7_1_eax) {
            return false;
        }
    }

    let Some(l0d_0) = find_leaf(supported, 0x0000_000d, 0) else {
        return false;
    };
    let host_xcr0 = u64::from(l0d_0.eax) | (u64::from(l0d_0.edx) << 32);
    if (host_xcr0 & TAG_XCR0_MASK) != TAG_XCR0_MASK {
        return false;
    }

    let Some(l0d_1) = find_leaf(supported, 0x0000_000d, 1) else {
        return false;
    };
    if !has_all(l0d_1.eax, L0D_1_EAX_TAG) {
        return false;
    }

    let Some(ext1) = find_leaf(supported, 0x8000_0001, 0) else {
        return false;
    };
    if !has_all(ext1.ecx, profile.ext1_ecx) || !has_all(ext1.edx, profile.ext1_edx) {
        return false;
    }

    let Some(ext8) = find_leaf(supported, 0x8000_0008, 0) else {
        return false;
    };
    let host_phys_bits = (ext8.eax & 0xff) as u8;
    host_phys_bits >= profile.max_phys_bits
}

/// Returns all [`CpuGenTag`]s strictly satisfied by `supported`, in canonical order.
pub(super) fn supported_cpu_tags(supported: &[KvmCpuidEntry2]) -> Vec<CpuGenTag> {
    CpuGenTag::ALL
        .into_iter()
        .filter(|&tag| host_satisfies_tag(supported, tag))
        .collect()
}

// ---------------------------------------------------------------------------
// Deduplication and CPUID construction
// ---------------------------------------------------------------------------

/// Deduplicate identical `(function, index)` entries and reject conflicting duplicates (`#2156`).
fn validate_and_dedup_cpuid(
    supported: &[KvmCpuidEntry2],
) -> Result<Vec<KvmCpuidEntry2>, PlatformError> {
    let mut by_key: BTreeMap<(u32, u32), KvmCpuidEntry2> = BTreeMap::new();
    for &entry in supported {
        let key = (entry.function, entry.index);
        if let Some(prev) = by_key.get(&key) {
            if (prev.flags, prev.eax, prev.ebx, prev.ecx, prev.edx)
                != (entry.flags, entry.eax, entry.ebx, entry.ecx, entry.edx)
            {
                return Err(PlatformError::InvalidArgument);
            }
        } else {
            by_key.insert(key, entry);
        }
    }
    Ok(by_key.into_values().collect())
}

/// Build the KVM CPUID table for vCPU `vcpu_idx`.
///
/// - When `tag == Some(t)`: verifies `host_satisfies_tag(supported, t)` (returning
///   `Err(PlatformError::Unsupported)` if unsatisfied) and constructs a deterministic,
///   canonical CPUID table governed solely by `t`'s allowlist.
/// - When `tag == None`: retains host native ISA while stripping broken/unemulated/volatile
///   leaves and feature bits (`#1938`) and capping basic leaf `0x0000_0000.EAX <= 0x0d`.
///
/// In both modes, conflicting duplicate `(function, index)` entries in `supported` are
/// rejected with `Err(PlatformError::InvalidArgument)` (`#2156`).
pub(super) fn build_vcpu_cpuid(
    supported: &[KvmCpuidEntry2],
    tag: Option<CpuGenTag>,
    vcpu_idx: u32,
    _vcpu_count: u32,
    tsc_deadline: u32,
) -> Result<Vec<KvmCpuidEntry2>, PlatformError> {
    let deduped = validate_and_dedup_cpuid(supported)?;
    match tag {
        Some(t) => build_tagged_cpuid(&deduped, t, vcpu_idx, tsc_deadline),
        None => Ok(sanitize_host_cpuid(&deduped, vcpu_idx, tsc_deadline)),
    }
}

fn entry(
    function: u32,
    index: u32,
    flags: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
) -> KvmCpuidEntry2 {
    KvmCpuidEntry2 {
        function,
        index,
        flags,
        eax,
        ebx,
        ecx,
        edx,
        padding: [0; 3],
    }
}

fn brand_word(brand: &[u8; 48], offset: usize) -> u32 {
    u32::from_le_bytes([
        brand[offset],
        brand[offset + 1],
        brand[offset + 2],
        brand[offset + 3],
    ])
}

fn build_tagged_cpuid(
    supported: &[KvmCpuidEntry2],
    tag: CpuGenTag,
    vcpu_idx: u32,
    tsc_deadline: u32,
) -> Result<Vec<KvmCpuidEntry2>, PlatformError> {
    if !host_satisfies_tag(supported, tag) {
        return Err(PlatformError::Unsupported);
    }
    let profile = tag.profile();
    let (v_ebx, v_edx, v_ecx) = profile.vendor.leaf0_regs();
    let max_leaf7_subleaf = u32::from(profile.leaf7_1_eax != 0);

    let mut out = Vec::with_capacity(20);

    // 0x0000_0000: max basic leaf (0x0d) + vendor ID.
    out.push(entry(
        0x0000_0000,
        0,
        0,
        MAX_BASIC_LEAF,
        v_ebx,
        v_ecx,
        v_edx,
    ));

    // 0x0000_0001: canonical signature, 64-byte CLFLUSH line size (8 << 8), APIC ID in EBX[31:24].
    out.push(entry(
        0x0000_0001,
        0,
        0,
        profile.signature_eax,
        (8 << 8) | ((vcpu_idx & 0xff) << 24),
        profile.leaf1_ecx | tsc_deadline | CPUID_1_ECX_HYPERVISOR,
        profile.leaf1_edx,
    ));

    // 0x0000_0007 subleaf 0 (and optional subleaf 1).
    out.push(entry(
        0x0000_0007,
        0,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        max_leaf7_subleaf,
        profile.leaf7_0_ebx,
        profile.leaf7_0_ecx,
        profile.leaf7_0_edx,
    ));
    if profile.leaf7_1_eax != 0 {
        out.push(entry(
            0x0000_0007,
            1,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            profile.leaf7_1_eax,
            0,
            0,
            0,
        ));
    }

    // 0x0000_000b: x2APIC extended topology (independent of vcpu_count for stable BSP view).
    out.push(entry(
        0x0000_000b,
        0,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        0,
        1,
        0x0100,
        vcpu_idx,
    ));
    out.push(entry(
        0x0000_000b,
        1,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        0,
        1,
        0x0201,
        vcpu_idx,
    ));

    // 0x0000_000d: architectural XSAVE layout for TAG_XCR0_MASK (x87, SSE, YMM, AVX-512).
    out.push(entry(
        0x0000_000d,
        0,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        TAG_XCR0_MASK as u32,
        TAG_XSAVE_STD_SIZE,
        TAG_XSAVE_STD_SIZE,
        (TAG_XCR0_MASK >> 32) as u32,
    ));
    out.push(entry(
        0x0000_000d,
        1,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        L0D_1_EAX_TAG,
        TAG_XSAVE_COMPACT_SIZE,
        0,
        0,
    ));
    // Subleaf 2: YMM (256 bytes at offset 576).
    out.push(entry(
        0x0000_000d,
        2,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        256,
        576,
        0,
        0,
    ));
    // Subleaf 5: AVX-512 opmask (64 bytes at offset 1088).
    out.push(entry(
        0x0000_000d,
        5,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        64,
        1088,
        0,
        0,
    ));
    // Subleaf 6: AVX-512 ZMM_Hi256 (512 bytes at offset 1152).
    out.push(entry(
        0x0000_000d,
        6,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        512,
        1152,
        0,
        0,
    ));
    // Subleaf 7: AVX-512 Hi16_ZMM (1024 bytes at offset 1664).
    out.push(entry(
        0x0000_000d,
        7,
        KVM_CPUID_FLAG_SIGNIFIES_INDEX,
        1024,
        1664,
        0,
        0,
    ));

    // 0x4000_0000..=0x4000_0001: minimal KVM paravirt clock features (no async-PF/poll-control).
    out.push(entry(
        0x4000_0000,
        0,
        0,
        0x4000_0001,
        u32::from_le_bytes(*b"KVMK"),
        u32::from_le_bytes(*b"VMKV"),
        u32::from_le_bytes(*b"M\0\0\0"),
    ));
    out.push(entry(0x4000_0001, 0, 0, KVM_PV_TAG_FEATURES, 0, 0, 0));

    // 0x8000_0000..=0x8000_0008: extended features, brand string, and clamped MAXPHYADDR.
    out.push(entry(0x8000_0000, 0, 0, MAX_TAG_EXT_LEAF, 0, 0, 0));
    out.push(entry(
        0x8000_0001,
        0,
        0,
        0,
        0,
        profile.ext1_ecx,
        profile.ext1_edx,
    ));
    for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004]
        .into_iter()
        .enumerate()
    {
        let off = i * 16;
        out.push(entry(
            leaf,
            0,
            0,
            brand_word(profile.brand, off),
            brand_word(profile.brand, off + 4),
            brand_word(profile.brand, off + 8),
            brand_word(profile.brand, off + 12),
        ));
    }
    let addr_sizes_eax = u32::from(profile.max_phys_bits) | (u32::from(MAX_VIRT_ADDR_BITS) << 8);
    out.push(entry(0x8000_0008, 0, 0, addr_sizes_eax, 0, 0, 0));

    Ok(out)
}

fn xsave_std_size(entries: &[KvmCpuidEntry2], mask: u64) -> u32 {
    let mut size = XSTATE_MIN_SIZE as u32;
    for i in 2..63u32 {
        if (mask & (1u64 << i)) != 0
            && let Some(e) = find_leaf(entries, 0x0000_000d, i)
        {
            size = size.max(e.ebx.saturating_add(e.eax));
        }
    }
    size
}

fn xsave_compact_size(entries: &[KvmCpuidEntry2], mask: u64) -> u32 {
    let mut size = XSTATE_MIN_SIZE as u32;
    for i in 2..63u32 {
        if (mask & (1u64 << i)) != 0
            && let Some(e) = find_leaf(entries, 0x0000_000d, i)
        {
            if (e.ecx & (1 << 1)) != 0 {
                size = size.saturating_add(63) & !63;
            }
            size = size.saturating_add(e.eax);
        }
    }
    size
}

fn sanitize_host_cpuid(
    supported: &[KvmCpuidEntry2],
    vcpu_idx: u32,
    tsc_deadline: u32,
) -> Vec<KvmCpuidEntry2> {
    let mut entries: Vec<KvmCpuidEntry2> = supported
        .iter()
        .copied()
        .filter(|e| {
            // Drop basic leaves above 0x0d (0x0f, 0x10, 0x12, 0x14, 0x18, 0x1b..0x24, etc.)
            // as well as PMU leaves 0x0a and 0x8000_0022.
            if e.function <= 0x0000_ffff
                && (e.function > MAX_BASIC_LEAF || e.function == 0x0000_000a)
            {
                return false;
            }
            if e.function == 0x8000_0022 {
                return false;
            }
            if e.function == 0x0000_0007 && e.index > 1 {
                return false;
            }
            true
        })
        .collect();

    let has_leaf7_1 = entries
        .iter()
        .any(|e| e.function == 0x0000_0007 && e.index == 1);

    let mut guest_has_avx = false;
    let mut guest_has_avx512 = false;
    let mut guest_has_pku = false;

    for e in &mut entries {
        match (e.function, e.index) {
            (0x0000_0000, _) => {
                e.eax = e.eax.min(MAX_BASIC_LEAF);
            }
            (0x0000_0001, _) => {
                e.ebx = (e.ebx & 0x00ff_ffff) | ((vcpu_idx & 0xff) << 24);
                // KVM in Linux 6.1 and 6.6 leaves HYPERVISOR out of its supported set;
                // without it a guest never looks for the KVM leaves.
                e.ecx = (e.ecx & !L1_ECX_STRIP) | tsc_deadline | CPUID_1_ECX_HYPERVISOR;
                e.edx &= !L1_EDX_STRIP;
                guest_has_avx = (e.ecx & L1_ECX_AVX) != 0;
            }
            (0x0000_0007, 0) => {
                e.eax = e.eax.min(u32::from(has_leaf7_1));
                e.ebx &= !L7_0_EBX_STRIP;
                e.ecx &= !L7_0_ECX_STRIP;
                e.edx &= !L7_0_EDX_STRIP;
                guest_has_avx512 = (e.ebx & L7_0_EBX_AVX512F) != 0;
                guest_has_pku = (e.ecx & L7_0_ECX_PKU) != 0;
            }
            (0x0000_0007, 1) => {
                e.eax &= !L7_1_EAX_STRIP;
                e.ebx = 0;
                e.ecx = 0;
                e.edx &= !L7_1_EDX_STRIP;
            }
            (0x0000_000b, _) => {
                e.edx = vcpu_idx;
            }
            (0x4000_0001, _) => {
                e.eax &= !KVM_PV_STRIP;
            }
            (0x8000_0001, _) => {
                e.ecx &= !EXT1_ECX_STRIP;
            }
            (0x8000_0008, _) => {
                let virt = ((e.eax >> 8) & 0xff) as u8;
                if virt > MAX_VIRT_ADDR_BITS {
                    e.eax = (e.eax & !0x0000_ff00) | (u32::from(MAX_VIRT_ADDR_BITS) << 8);
                }
            }
            _ => {}
        }
    }

    // Clamp leaf 0x0d XCR0 (stripping MPX bits 3-4, AMX bits 17-18, and supervisor XSS)
    // and recompute standard/compacted XSAVE sizes from the retained subleaves.
    if let Some(l0d_0) = find_leaf(&entries, 0x0000_000d, 0) {
        let host_xcr0 = u64::from(l0d_0.eax) | (u64::from(l0d_0.edx) << 32);
        let mut guest_xcr0 = (host_xcr0 & SANITIZED_XCR0_ALLOW) | XFEATURE_MASK_FPSSE;
        if !guest_has_avx {
            guest_xcr0 &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
        }
        if !guest_has_avx512 || (guest_xcr0 & XFEATURE_MASK_AVX512) != XFEATURE_MASK_AVX512 {
            guest_xcr0 &= !XFEATURE_MASK_AVX512;
        }
        if !guest_has_pku {
            guest_xcr0 &= !XFEATURE_MASK_PKRU;
        }
        let std_sz = xsave_std_size(&entries, guest_xcr0);
        let compact_sz = xsave_compact_size(&entries, guest_xcr0);
        for e in &mut entries {
            if e.function == 0x0000_000d {
                if e.index == 0 {
                    e.eax = guest_xcr0 as u32;
                    e.edx = (guest_xcr0 >> 32) as u32;
                    e.ebx = std_sz;
                    e.ecx = std_sz;
                } else if e.index == 1 {
                    e.eax &= !L0D_1_EAX_XFD;
                    e.ecx = 0;
                    e.edx = 0;
                    if e.ebx != 0 {
                        e.ebx = compact_sz;
                    }
                }
            }
        }
        entries.retain(|e| {
            !(e.function == 0x0000_000d
                && e.index >= 2
                && (e.index >= 63 || (guest_xcr0 & (1u64 << e.index)) == 0))
        });
    }

    entries
}

// ---------------------------------------------------------------------------
// Canonical MSR allowlist for tagged VMs
// ---------------------------------------------------------------------------

/// Architectural core MSRs + minimal KVM clock MSRs saved for tagged VMs.
///
/// Excludes volatile or stripped-feature MSRs (`IA32_UMWAIT_CONTROL`, `IA32_TSX_CTRL`,
/// `IA32_XFD`, `IA32_XFD_ERR`, `MSR_KVM_ASYNC_PF_*`, `MSR_KVM_POLL_CONTROL`,
/// `MSR_KVM_STEAL_TIME`, `MSR_KVM_PV_EOI_EN`, `IA32_XSS`, `IA32_SPEC_CTRL`,
/// `IA32_FEATURE_CONTROL`, `MISC_FEATURES_ENABLES`) so upgrading the host Linux kernel
/// never changes `save_msrs` or the `machine_view` digest.
const TAG_CORE_MSRS: &[u32] = &[
    0x0000_0010, // IA32_TSC
    0x0000_003b, // IA32_TSC_ADJUST
    0x0000_0174, // IA32_SYSENTER_CS
    0x0000_0175, // IA32_SYSENTER_ESP
    0x0000_0176, // IA32_SYSENTER_EIP
    0x0000_017a, // IA32_MCG_STATUS
    0x0000_017b, // IA32_MCG_CTL
    0x0000_01a0, // IA32_MISC_ENABLE
    0x0000_01d9, // IA32_DEBUGCTL
    0x0000_0277, // IA32_PAT
    0x0000_06e0, // IA32_TSC_DEADLINE
    0xc000_0081, // STAR
    0xc000_0082, // LSTAR
    0xc000_0083, // CSTAR
    0xc000_0084, // SFMASK
    0xc000_0102, // KERNEL_GS_BASE
    0xc000_0103, // TSC_AUX
    0x4b56_4d00, // WALL_CLOCK_NEW
    0x4b56_4d01, // SYSTEM_TIME_NEW
];

/// Returns the deterministic MSR save list for `tag`, intersecting [`TAG_CORE_MSRS`]
/// with `host_supported_msrs` and appending the always-saved MTRRs.
pub(super) fn tag_save_msrs(
    _tag: CpuGenTag,
    host_supported_msrs: &[u32],
    always_saved_msrs: &[u32],
) -> Vec<u32> {
    let mut msrs = Vec::with_capacity(TAG_CORE_MSRS.len() + always_saved_msrs.len());
    for &msr in TAG_CORE_MSRS {
        if host_supported_msrs.contains(&msr) {
            msrs.push(msr);
        }
    }
    msrs.extend_from_slice(always_saved_msrs);
    msrs
}

#[cfg(test)]
#[path = "cpu_profile_test.rs"]
mod tests;
