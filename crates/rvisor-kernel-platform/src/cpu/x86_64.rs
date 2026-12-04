//! Host CPU feature probing on Linux x86-64 and portable x86-64 feature decoders.

use rvisor_kernel_arch::x86_64::{
    CpuFeatures as X86_64CpuFeatures, XFEATURE_MASK_AVX512, XFEATURE_MASK_SSE, XFEATURE_MASK_YMM,
    cpuid_guest,
};

use super::ami_caps;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) mod probe {
    //! Host CPU description on Linux x86-64: raw CPUID feature leaves, `XCR0`
    //! (via `xgetbv(0)` when `OSXSAVE` is set), cache-line flush size, and
    //! physical/virtual address widths.

    use core::arch::asm;
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    use rvisor_kernel_arch::x86_64::{CpuFeatures, cpuid_guest};

    /// Intel AMX `XTILE_DATA` (`XCR0` bit 18), which Linux omits from default
    /// task state until `arch_prctl(ARCH_REQ_XCOMP_PERM)` is requested.
    const XFEATURE_MASK_XTILE_DATA: u64 = 1 << 18;
    const AT_PAGESZ: u64 = 6;
    const FALLBACK_PAGE_SIZE: u32 = 4096;
    pub(in crate::cpu) const EXT_LEAF7_EDX_INVARIANT_TSC: u32 = 1 << 8;
    pub(in crate::cpu) const EXT_LEAF1_EDX_RDTSCP: u32 = 1 << 27;
    pub(in crate::cpu) const LEAF7_EBX_FSGSBASE: u32 = 1 << 0;

    unsafe extern "C" {
        fn getauxval(kind: u64) -> u64;
    }

    /// Read `XCR0` via `xgetbv(0)`.
    ///
    /// # Safety
    /// Caller must have verified `CPUID(1).ECX[27]` (`OSXSAVE`) is set so
    /// `xgetbv` is permitted at Ring 3 without raising `#UD`.
    #[inline]
    unsafe fn read_xcr0() -> u64 {
        let eax: u32;
        let edx: u32;
        // SAFETY: Caller verified OSXSAVE is set; `xgetbv` with ECX=0 only
        // reads XCR0 into EDX:EAX and touches no memory or flags.
        unsafe {
            asm!(
                "xgetbv",
                in("ecx") 0u32,
                out("eax") eax,
                out("edx") edx,
                options(nomem, nostack, preserves_flags),
            );
        }
        ((edx as u64) << 32) | (eax as u64)
    }

    /// Probe the host x86-64 CPU via `CPUID` and `XGETBV(0)`.
    ///
    /// Returns the raw host [`CpuFeatures`] descriptor; call
    /// [`CpuFeatures::guest_view`] to project to the normalized Ring-3
    /// guest-visible baseline for scheduling fingerprints and snapshots.
    pub fn host_cpu_features() -> CpuFeatures {
        let mut f = CpuFeatures::default();

        let leaf0 = __cpuid(0);
        let max_basic = leaf0.eax;
        f.vendor_id[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
        f.vendor_id[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
        f.vendor_id[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

        if max_basic >= 1 {
            let leaf1 = __cpuid(1);
            f.leaf1_ecx = leaf1.ecx;
            f.leaf1_edx = leaf1.edx;
            f.clflush_size = ((leaf1.ebx >> 8) & 0xff) as u8;
        }

        if max_basic >= 7 {
            let leaf7_0 = __cpuid_count(7, 0);
            f.leaf7_ebx = leaf7_0.ebx;
            f.leaf7_ecx = leaf7_0.ecx;
            f.leaf7_edx = leaf7_0.edx;
            if leaf7_0.eax >= 1 {
                let leaf7_1 = __cpuid_count(7, 1);
                f.leaf7_1_eax = leaf7_1.eax;
            }
        }

        if (f.leaf1_ecx & cpuid_guest::LEAF1_ECX_OSXSAVE) != 0 {
            // SAFETY: OSXSAVE (CPUID(1).ECX bit 27) is set above.
            f.xcr0 = unsafe { read_xcr0() } & !XFEATURE_MASK_XTILE_DATA;
        } else {
            f.xcr0 = 0;
        }

        let ext0 = __cpuid(0x8000_0000);
        let max_ext = ext0.eax;
        if max_ext >= 0x8000_0001 {
            let ext1 = __cpuid(0x8000_0001);
            f.ext_leaf1_ecx = ext1.ecx;
            f.ext_leaf1_edx = ext1.edx;
        }
        if max_ext >= 0x8000_0008 {
            let ext8 = __cpuid(0x8000_0008);
            f.phys_addr_bits = (ext8.eax & 0xff) as u8;
            f.virt_addr_bits = ((ext8.eax >> 8) & 0xff) as u8;
        }

        f
    }

    /// Probe everything the offline Machine Registry and the worker report about this x86-64 host:
    /// the raw [`CpuFeatures`] and the guest view, host page size (`AT_PAGESZ`), decoded `CLFLUSH`
    /// line size, physical/virtual address widths, Invariant TSC (`CPUID 0x8000_0007 EDX[8]`),
    /// `RDTSCP`, `FSGSBASE`, `XCR0`, and the `rvisor_infra_ami::cpu_caps::X86_*` mask (see
    /// [`super::x86_64_ami_cpu_caps_mask`]).
    pub fn x86_64_host_info() -> super::X86_64HostInfo {
        let features = host_cpu_features();
        // SAFETY: `getauxval` only reads this process's auxiliary vector.
        let page_size = unsafe { getauxval(AT_PAGESZ) };
        let page_size_bytes = match u32::try_from(page_size) {
            Ok(0) | Err(_) => FALLBACK_PAGE_SIZE,
            Ok(p) => p,
        };
        let max_ext = __cpuid(0x8000_0000).eax;
        let has_invariant_tsc =
            max_ext >= 0x8000_0007 && (__cpuid(0x8000_0007).edx & EXT_LEAF7_EDX_INVARIANT_TSC) != 0;

        super::X86_64HostInfo {
            features,
            guest_view: features.guest_view(),
            page_size_bytes,
            clflush_line_bytes: super::decode_clflush_line_bytes(features.clflush_size),
            phys_addr_bits: features.phys_addr_bits,
            virt_addr_bits: features.virt_addr_bits,
            has_invariant_tsc,
            has_rdtscp: (features.ext_leaf1_edx & EXT_LEAF1_EDX_RDTSCP) != 0,
            has_fsgsbase: (features.leaf7_ebx & LEAF7_EBX_FSGSBASE) != 0,
            xcr0_mask: features.xcr0,
            ami_cpu_caps_mask: super::x86_64_ami_cpu_caps_mask(&features),
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use probe::{host_cpu_features, x86_64_host_info};

/// What the offline Machine Registry and the worker record about an x86-64 host. Produced live by
/// `x86_64_host_info()` on Linux x86-64; the decoders that fill the derived fields are pure and
/// available on every architecture.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct X86_64HostInfo {
    /// Raw host CPU description (`host_cpu_features()`).
    pub features: X86_64CpuFeatures,
    /// What a guest booted on this host is shown (`features.guest_view()`).
    pub guest_view: X86_64CpuFeatures,
    /// Host page size from `AT_PAGESZ` (4096 if the auxv entry is missing or out of range).
    pub page_size_bytes: u32,
    /// Decoded `CLFLUSH` line size in bytes ([`decode_clflush_line_bytes`]).
    pub clflush_line_bytes: u32,
    /// Physical address width (`features.phys_addr_bits`).
    pub phys_addr_bits: u8,
    /// Virtual/linear address width (`features.virt_addr_bits`).
    pub virt_addr_bits: u8,
    /// Whether the host reports Invariant TSC (`CPUID 0x8000_0007 EDX[8]`).
    pub has_invariant_tsc: bool,
    /// Whether the host reports `RDTSCP` (`CPUID 0x8000_0001 EDX[27]`).
    pub has_rdtscp: bool,
    /// Whether the host reports `FSGSBASE` (`CPUID(7, 0) EBX[0]`).
    pub has_fsgsbase: bool,
    /// Enabled `XCR0` component mask (`features.xcr0`).
    pub xcr0_mask: u64,
    /// [`x86_64_ami_cpu_caps_mask`] of the raw `features`.
    pub ami_cpu_caps_mask: u64,
}

/// The `rvisor_infra_ami::cpu_caps` mask of an x86-64 host: bits `0..=7` at exactly the positions
/// of `X86_SSE4_2`, `X86_AES_NI`, `X86_PCLMULQDQ`, `X86_AVX2`, `X86_AVX512F`, `X86_AVX512_VNNI`,
/// `X86_AVX512_BF16`, and `X86_AMX_TILE`, decoded from the raw CPUID feature leaves:
/// - `leaf1_ecx`: `SSE4_2` (bit 20), `AES_NI` (bit 25), `PCLMULQDQ` (bit 1)
/// - `leaf7_ebx`: `AVX2` (bit 5), `AVX512F` (bit 16)
/// - `leaf7_ecx`: `AVX512_VNNI` (bit 11)
/// - `leaf7_1_eax`: `AVX512_BF16` (bit 5)
/// - `leaf7_edx`: `AMX_TILE` (bit 24)
///
/// Every other bit is 0.
///
/// Pass the raw host features, not `guest_view()`: this matches `/proc/cpuinfo` `flags` in
/// `rvisor-infra-ami` to verify the silicon a machine class promises (for example Sapphire Rapids
/// includes `amx_tile`, which `guest_view()` hides and whose `XFEATURE_MASK_XTILE_DATA` bit is
/// stripped from `xcr0` by `host_cpu_features()` because Linux omits it until
/// `arch_prctl(ARCH_REQ_XCOMP_PERM)`).
pub const fn x86_64_ami_cpu_caps_mask(features: &X86_64CpuFeatures) -> u64 {
    let mut mask = 0;
    if features.leaf1_ecx & (1 << 20) != 0 {
        mask |= ami_caps::X86_SSE4_2;
    }
    if features.leaf1_ecx & (1 << 25) != 0 {
        mask |= ami_caps::X86_AES_NI;
    }
    if features.leaf1_ecx & (1 << 1) != 0 {
        mask |= ami_caps::X86_PCLMULQDQ;
    }
    if features.leaf7_ebx & (1 << 5) != 0 {
        mask |= ami_caps::X86_AVX2;
    }
    if features.leaf7_ebx & (1 << 16) != 0 {
        mask |= ami_caps::X86_AVX512F;
    }
    if features.leaf7_ecx & (1 << 11) != 0 {
        mask |= ami_caps::X86_AVX512_VNNI;
    }
    if features.leaf7_1_eax & (1 << 5) != 0 {
        mask |= ami_caps::X86_AVX512_BF16;
    }
    if features.leaf7_edx & (1 << 24) != 0 {
        mask |= ami_caps::X86_AMX_TILE;
    }
    mask
}

// x86-64 psABI microarchitecture level feature masks. Bits already named in
// `rvisor_kernel_arch::x86_64` are reused directly.
const V2_LEAF1_ECX: u32 = (1 << 0) // SSE3
    | (1 << 9) // SSSE3
    | (1 << 13) // CMPXCHG16B
    | (1 << 19) // SSE4.1
    | (1 << 20) // SSE4.2
    | (1 << 23); // POPCNT
const V2_EXT_LEAF1_ECX: u32 = 1 << 0; // LAHF/SAHF in long mode (LAHF_LM)

const V3_LEAF1_ECX: u32 = (1 << 12) // FMA
    | (1 << 22) // MOVBE
    | cpuid_guest::LEAF1_ECX_OSXSAVE // OSXSAVE (bit 27)
    | cpuid_guest::LEAF1_ECX_AVX // AVX (bit 28)
    | (1 << 29); // F16C
const V3_LEAF7_EBX: u32 = (1 << 3) // BMI1
    | (1 << 5) // AVX2
    | (1 << 8); // BMI2
const V3_EXT_LEAF1_ECX: u32 = 1 << 5; // LZCNT (ABM)
const V3_XCR0: u64 = XFEATURE_MASK_SSE | XFEATURE_MASK_YMM;

const V4_LEAF7_EBX: u32 = (1 << 16) // AVX512F
    | (1 << 17) // AVX512DQ
    | (1 << 28) // AVX512CD
    | (1 << 30) // AVX512BW
    | (1 << 31); // AVX512VL
const V4_XCR0: u64 = XFEATURE_MASK_AVX512;

/// Highest x86-64 psABI microarchitecture level (1..=4) that `features` satisfies.
pub const fn x86_64_microarch_level(features: &X86_64CpuFeatures) -> u8 {
    if (features.leaf1_ecx & V2_LEAF1_ECX) != V2_LEAF1_ECX
        || (features.ext_leaf1_ecx & V2_EXT_LEAF1_ECX) != V2_EXT_LEAF1_ECX
    {
        return 1;
    }
    if (features.leaf1_ecx & V3_LEAF1_ECX) != V3_LEAF1_ECX
        || (features.leaf7_ebx & V3_LEAF7_EBX) != V3_LEAF7_EBX
        || (features.ext_leaf1_ecx & V3_EXT_LEAF1_ECX) != V3_EXT_LEAF1_ECX
        || (features.xcr0 & V3_XCR0) != V3_XCR0
    {
        return 2;
    }
    if (features.leaf7_ebx & V4_LEAF7_EBX) != V4_LEAF7_EBX || (features.xcr0 & V4_XCR0) != V4_XCR0 {
        return 3;
    }
    4
}

/// Decode `CPUID(1).EBX[15:8]` (`clflush_size`, in 8-byte units) to bytes.
pub const fn decode_clflush_line_bytes(clflush_size: u8) -> u32 {
    (clflush_size as u32) * 8
}
