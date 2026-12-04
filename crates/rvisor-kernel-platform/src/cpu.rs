//! Host CPU feature probing on Linux (`aarch64` and `x86_64`) and portable feature decoders.

use rvisor_kernel_arch::arm64::{CpuFeatures as Arm64CpuFeatures, hwcap, hwcap2};
use rvisor_kernel_arch::x86_64::{
    CpuFeatures as X86_64CpuFeatures, XFEATURE_MASK_AVX512, XFEATURE_MASK_SSE, XFEATURE_MASK_YMM,
    cpuid_guest,
};

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod imp {
    //! Host CPU description on Linux arm64: what the host kernel tells this process in `AT_HWCAP` /
    //! `AT_HWCAP2`, and the ID and cache registers a guest on this host reads directly.

    use core::arch::asm;

    use rvisor_kernel_arch::arm64::CpuFeatures;

    use crate::sys;

    const AT_HWCAP: u64 = sys::AT_HWCAP as u64;
    const AT_HWCAP2: u64 = sys::AT_HWCAP2 as u64;
    const HWCAP_CPUID: u64 = 1 << 11;
    const HWCAP_PACA: u64 = 1 << 30;
    const PR_PAC_GET_ENABLED_KEYS: usize = 61;
    const AT_PAGESZ: u64 = sys::AT_PAGESZ as u64;
    const FALLBACK_PAGE_SIZE: u32 = 4096;

    unsafe extern "C" {
        fn getauxval(kind: u64) -> u64;
    }

    macro_rules! mrs {
        ($reg:literal) => {{
            let v: u64;
            // SAFETY: an EL0 read of a register Linux exposes to user space; no memory is touched.
            unsafe { asm!(concat!("mrs {}, ", $reg), out(reg) v, options(nomem, nostack)) };
            v
        }};
    }

    /// Probe the host. ID registers are read only when the host kernel emulates EL0 access to them
    /// (`HWCAP_CPUID`); they stay 0 otherwise.
    pub fn host_cpu_features() -> CpuFeatures {
        // SAFETY: `getauxval` only reads this process's auxiliary vector.
        let (hwcap, hwcap2) = unsafe { (getauxval(AT_HWCAP), getauxval(AT_HWCAP2)) };
        let mut f = CpuFeatures {
            hwcap,
            hwcap2,
            dczid_el0: mrs!("dczid_el0") as u32,
            ctr_el0: mrs!("ctr_el0") as u32,
            ..CpuFeatures::default()
        };
        if hwcap & HWCAP_CPUID != 0 {
            f.id_aa64isar0 = mrs!("id_aa64isar0_el1");
            f.id_aa64isar1 = mrs!("id_aa64isar1_el1");
            f.id_aa64pfr0 = mrs!("id_aa64pfr0_el1");
            f.id_aa64pfr1 = mrs!("id_aa64pfr1_el1");
            f.id_aa64mmfr0 = mrs!("id_aa64mmfr0_el1");
            f.id_aa64mmfr1 = mrs!("id_aa64mmfr1_el1");
        }
        f
    }

    /// Whether guest stubs run with pointer-authentication address keys off: true on a host without
    /// PAC, or when the host kernel has per-thread key control (Linux 5.13+), which the stubs use.
    /// When false, guest signatures depend on the stub process's keys and a snapshot of a guest built
    /// with PAC does not restore into another process.
    pub fn guest_pac_keys_disabled() -> bool {
        // SAFETY: getauxval only reads the auxv; PR_PAC_GET_ENABLED_KEYS only reads this thread's state.
        unsafe {
            getauxval(AT_HWCAP) & HWCAP_PACA == 0
                || sys::syscall6(sys::SYS_PRCTL, PR_PAC_GET_ENABLED_KEYS, 0, 0, 0, 0, 0) >= 0
        }
    }

    /// Probe everything the offline Machine Registry and the worker report about this arm64 host:
    /// the raw [`CpuFeatures`] and the guest view, PAC key control, the generic-timer frequency
    /// (`CNTFRQ_EL0`), the host page size (`AT_PAGESZ`), decoded `DCZID_EL0` / `CTR_EL0` geometry,
    /// and the `rvisor_infra_ami::cpu_caps::ARM64_*` mask (see [`super::arm64_ami_cpu_caps_mask`]).
    pub fn arm64_host_info() -> super::Arm64HostInfo {
        let features = host_cpu_features();
        // SAFETY: `getauxval` only reads this process's auxiliary vector.
        let page_size = unsafe { getauxval(AT_PAGESZ) };
        let page_size_bytes = match u32::try_from(page_size) {
            Ok(0) | Err(_) => FALLBACK_PAGE_SIZE,
            Ok(p) => p,
        };
        super::Arm64HostInfo {
            features,
            guest_view: features.guest_view(),
            pac_keys_disabled: guest_pac_keys_disabled(),
            cntfrq_hz: mrs!("cntfrq_el0"),
            page_size_bytes,
            dczid_block_bytes: super::decode_dczid_block_bytes(features.dczid_el0),
            ctr_dminline_bytes: super::decode_ctr_dminline_bytes(features.ctr_el0),
            ctr_iminline_bytes: super::decode_ctr_iminline_bytes(features.ctr_el0),
            ami_cpu_caps_mask: super::arm64_ami_cpu_caps_mask(&features),
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod imp {
    //! Host CPU description on Linux x86-64: raw CPUID feature leaves, `XCR0`
    //! (via `xgetbv(0)` when `OSXSAVE` is set), cache-line flush size, and
    //! physical/virtual address widths.

    use core::arch::asm;
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    use rvisor_kernel_arch::x86_64::{CpuFeatures, cpuid_guest};

    /// Intel AMX `XTILE_DATA` (`XCR0` bit 18), which Linux omits from default
    /// task state until `arch_prctl(ARCH_REQ_XCOMP_PERM)` is requested.
    const XFEATURE_MASK_XTILE_DATA: u64 = 1 << 18;
    const AT_PAGESZ: u64 = crate::sys::AT_PAGESZ as u64;
    const FALLBACK_PAGE_SIZE: u32 = 4096;
    const EXT_LEAF7_EDX_INVARIANT_TSC: u32 = 1 << 8;
    const EXT_LEAF1_EDX_RDTSCP: u32 = 1 << 27;
    const LEAF7_EBX_FSGSBASE: u32 = 1 << 0;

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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn x86_64_host_cpu_features_probe_and_guest_view() {
            let host = host_cpu_features();
            assert_ne!(host.vendor_id, [0; 12], "vendor_id must be non-empty");
            assert_ne!(host.leaf1_edx & (1 << 26), 0, "SSE2 must be set on x86-64");
            assert!(
                host.clflush_size >= 8,
                "clflush_size ({}) must be >= 8 (64-byte line)",
                host.clflush_size
            );
            assert!(
                host.phys_addr_bits >= 36,
                "phys_addr_bits ({}) must be >= 36",
                host.phys_addr_bits
            );
            assert!(
                host.virt_addr_bits >= 48,
                "virt_addr_bits ({}) must be >= 48",
                host.virt_addr_bits
            );

            let view = host.guest_view();
            assert!(host.is_superset_of(&view));
            assert_eq!(view.guest_view(), view);
            assert_eq!(view.vendor_id, [0; 12]);
            assert_eq!(view._pad, 0);
            assert_eq!(view.reserved, [0; 2]);
        }

        #[test]
        fn x86_64_host_info_live_probe() {
            let info = x86_64_host_info();
            assert_eq!(info.features, host_cpu_features());
            assert_eq!(info.guest_view, info.features.guest_view());
            assert_eq!(info.page_size_bytes, 4096);
            assert!(
                info.clflush_line_bytes >= 64,
                "clflush_line_bytes ({}) must be >= 64",
                info.clflush_line_bytes
            );
            assert_eq!(
                info.clflush_line_bytes,
                super::super::decode_clflush_line_bytes(info.features.clflush_size)
            );
            assert!(
                info.phys_addr_bits >= 36,
                "phys_addr_bits ({}) must be >= 36",
                info.phys_addr_bits
            );
            assert!(
                info.virt_addr_bits >= 48,
                "virt_addr_bits ({}) must be >= 48",
                info.virt_addr_bits
            );
            assert_eq!(info.phys_addr_bits, info.features.phys_addr_bits);
            assert_eq!(info.virt_addr_bits, info.features.virt_addr_bits);
            assert_eq!(
                info.has_rdtscp,
                (info.features.ext_leaf1_edx & EXT_LEAF1_EDX_RDTSCP) != 0
            );
            assert_eq!(
                info.has_fsgsbase,
                (info.features.leaf7_ebx & LEAF7_EBX_FSGSBASE) != 0
            );
            assert_eq!(info.xcr0_mask, info.features.xcr0);
            assert_eq!(
                info.ami_cpu_caps_mask,
                super::super::x86_64_ami_cpu_caps_mask(&info.features)
            );
            let max_ext = __cpuid(0x8000_0000).eax;
            let want_invariant_tsc = max_ext >= 0x8000_0007
                && (__cpuid(0x8000_0007).edx & EXT_LEAF7_EDX_INVARIANT_TSC) != 0;
            assert_eq!(info.has_invariant_tsc, want_invariant_tsc);
        }

        #[test]
        fn x86_64_host_microarch_level() {
            let raw = host_cpu_features();
            let raw_level = super::super::x86_64_microarch_level(&raw);
            let guest_level = super::super::x86_64_microarch_level(&raw.guest_view());
            eprintln!("x86_64 host microarch_level: raw=v{raw_level}, guest_view=v{guest_level}");
            assert!((1..=4).contains(&raw_level), "raw_level={raw_level}");
            assert!(
                (1..=raw_level).contains(&guest_level),
                "guest_level={guest_level} raw_level={raw_level}"
            );
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use imp::*;

// Arch-independent host-fact decoders: pure functions of a recorded
// `rvisor_kernel_arch::{arm64,x86_64}::CpuFeatures` or raw register value, so offline tooling on
// any host (and the unit tests on both CI architectures) decode the same way the live probe does.

/// Bit positions of `rvisor_infra_ami::cpu_caps::X86_*` (bits `0..=7`) and `ARM64_*`
/// (bits `32..=38`). Mirrored here because this crate sits below `rvisor-infra-ami` and must not
/// depend on it; `rvisor-infra-ami` owns the canonical values.
mod ami_caps {
    pub const X86_SSE4_2: u64 = 1 << 0;
    pub const X86_AES_NI: u64 = 1 << 1;
    pub const X86_PCLMULQDQ: u64 = 1 << 2;
    pub const X86_AVX2: u64 = 1 << 3;
    pub const X86_AVX512F: u64 = 1 << 4;
    pub const X86_AVX512_VNNI: u64 = 1 << 5;
    pub const X86_AVX512_BF16: u64 = 1 << 6;
    pub const X86_AMX_TILE: u64 = 1 << 7;

    pub const ARM64_NEON: u64 = 1 << 32;
    pub const ARM64_CRYPTO_AES: u64 = 1 << 33;
    pub const ARM64_LSE: u64 = 1 << 34;
    pub const ARM64_DOTPROD: u64 = 1 << 35;
    pub const ARM64_BF16: u64 = 1 << 36;
    pub const ARM64_SVE: u64 = 1 << 37;
    pub const ARM64_SVE2: u64 = 1 << 38;
}

/// `(source register is AT_HWCAP2, source bit, AMI cap bit)`.
const AMI_CAP_MAP: [(bool, u64, u64); 7] = [
    (false, hwcap::ASIMD, ami_caps::ARM64_NEON),
    (false, hwcap::AES, ami_caps::ARM64_CRYPTO_AES),
    (false, hwcap::ATOMICS, ami_caps::ARM64_LSE),
    (false, hwcap::ASIMDDP, ami_caps::ARM64_DOTPROD),
    (true, hwcap2::BF16, ami_caps::ARM64_BF16),
    (false, hwcap::SVE, ami_caps::ARM64_SVE),
    (true, hwcap2::SVE2, ami_caps::ARM64_SVE2),
];

/// What the offline Machine Registry and the worker record about an arm64 host. Produced live by
/// `arm64_host_info()` on Linux arm64; the decoders that fill the derived fields are pure and
/// available on every architecture.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Arm64HostInfo {
    /// Raw host CPU description (`host_cpu_features()`).
    pub features: Arm64CpuFeatures,
    /// What a guest booted on this host is shown (`features.guest_view()`).
    pub guest_view: Arm64CpuFeatures,
    /// `guest_pac_keys_disabled()`: guest stubs run with PAC address keys off.
    pub pac_keys_disabled: bool,
    /// Generic-timer counter frequency (`CNTFRQ_EL0`) in Hz.
    pub cntfrq_hz: u64,
    /// Host page size from `AT_PAGESZ` (4096 if the auxv entry is missing or out of range).
    pub page_size_bytes: u32,
    /// `DC ZVA` block size in bytes, `None` when `DC ZVA` is prohibited
    /// ([`decode_dczid_block_bytes`]).
    pub dczid_block_bytes: Option<u32>,
    /// Smallest data/unified cache line in bytes ([`decode_ctr_dminline_bytes`]).
    pub ctr_dminline_bytes: u32,
    /// Smallest instruction cache line in bytes ([`decode_ctr_iminline_bytes`]).
    pub ctr_iminline_bytes: u32,
    /// [`arm64_ami_cpu_caps_mask`] of the raw `features`.
    pub ami_cpu_caps_mask: u64,
}

/// The `rvisor_infra_ami::cpu_caps` mask of an arm64 host: bits `32..=38` at exactly the positions
/// of `ARM64_NEON`, `ARM64_CRYPTO_AES`, `ARM64_LSE`, `ARM64_DOTPROD`, `ARM64_BF16`, `ARM64_SVE` and
/// `ARM64_SVE2`, from `AT_HWCAP` `ASIMD`/`AES`/`ATOMICS`/`ASIMDDP`/`SVE` and `AT_HWCAP2`
/// `BF16`/`SVE2`. Every other bit is 0.
///
/// Pass the raw host features, not `guest_view()`: the Machine Registry verifies the silicon a
/// machine class promises (Graviton3 includes `SVE`, Neoverse V2 adds `SVE2`), which the guest
/// view deliberately hides from guests.
pub const fn arm64_ami_cpu_caps_mask(features: &Arm64CpuFeatures) -> u64 {
    let mut mask = 0;
    let mut i = 0;
    while i < AMI_CAP_MAP.len() {
        let (is_hwcap2, src, cap) = AMI_CAP_MAP[i];
        let reg = if is_hwcap2 {
            features.hwcap2
        } else {
            features.hwcap
        };
        if reg & src != 0 {
            mask |= cap;
        }
        i += 1;
    }
    mask
}

/// `DCZID_EL0`: `None` when `DZP` (bit 4) prohibits `DC ZVA`, otherwise the block size
/// `4 << BS` bytes (`BS` = bits `[3:0]`, log2 of the size in 4-byte words; at most 2 KiB on
/// Armv8/v9, and the 4-bit field cannot overflow a `u32`).
pub const fn decode_dczid_block_bytes(dczid_el0: u32) -> Option<u32> {
    if dczid_el0 & (1 << 4) != 0 {
        None
    } else {
        Some(4u32 << (dczid_el0 & 0xF))
    }
}

/// `CTR_EL0.DminLine` (bits `[19:16]`, log2 words): smallest data/unified cache line in bytes.
pub const fn decode_ctr_dminline_bytes(ctr_el0: u32) -> u32 {
    4u32 << ((ctr_el0 >> 16) & 0xF)
}

/// `CTR_EL0.IminLine` (bits `[3:0]`, log2 words): smallest instruction cache line in bytes.
pub const fn decode_ctr_iminline_bytes(ctr_el0: u32) -> u32 {
    4u32 << (ctr_el0 & 0xF)
}

#[cfg(test)]
mod arm64_host_info_tests {
    use super::ami_caps::*;
    use super::*;

    const GRAVITON3_SET: u64 =
        ARM64_NEON | ARM64_CRYPTO_AES | ARM64_LSE | ARM64_DOTPROD | ARM64_BF16 | ARM64_SVE;
    const NEOVERSE_V2_SET: u64 = GRAVITON3_SET | ARM64_SVE2;

    fn feats(hwcap: u64, hwcap2: u64) -> Arm64CpuFeatures {
        Arm64CpuFeatures {
            hwcap,
            hwcap2,
            ..Arm64CpuFeatures::default()
        }
    }

    #[test]
    fn ami_cap_bits_match_rvisor_infra_ami() {
        // Canonical values from `rvisor_infra_ami::cpu_caps`.
        assert_eq!(ARM64_NEON, 1 << 32);
        assert_eq!(ARM64_CRYPTO_AES, 1 << 33);
        assert_eq!(ARM64_LSE, 1 << 34);
        assert_eq!(ARM64_DOTPROD, 1 << 35);
        assert_eq!(ARM64_BF16, 1 << 36);
        assert_eq!(ARM64_SVE, 1 << 37);
        assert_eq!(ARM64_SVE2, 1 << 38);
        assert_eq!(NEOVERSE_V2_SET, 0x7F << 32);
    }

    #[test]
    fn ami_mask_is_zero_without_features() {
        assert_eq!(arm64_ami_cpu_caps_mask(&Arm64CpuFeatures::default()), 0);
    }

    #[test]
    fn ami_mask_maps_each_hwcap_bit() {
        let cases: [(u64, u64, u64); 7] = [
            (1 << 1, 0, ARM64_NEON),
            (1 << 3, 0, ARM64_CRYPTO_AES),
            (1 << 8, 0, ARM64_LSE),
            (1 << 20, 0, ARM64_DOTPROD),
            (0, 1 << 14, ARM64_BF16),
            (1 << 22, 0, ARM64_SVE),
            (0, 1 << 1, ARM64_SVE2),
        ];
        for (hw, hw2, want) in cases {
            assert_eq!(
                arm64_ami_cpu_caps_mask(&feats(hw, hw2)),
                want,
                "hwcap={hw:#x} hwcap2={hw2:#x}"
            );
        }
    }

    #[test]
    fn ami_mask_graviton3_and_neoverse_v2() {
        let g3_hwcap = hwcap::FP
            | hwcap::ASIMD
            | hwcap::AES
            | hwcap::PMULL
            | hwcap::SHA1
            | hwcap::SHA2
            | hwcap::CRC32
            | hwcap::ATOMICS
            | hwcap::CPUID
            | hwcap::ASIMDDP
            | hwcap::SVE
            | hwcap::PACA
            | hwcap::PACG;
        let g3_hwcap2 = hwcap2::DCPODP | hwcap2::I8MM | hwcap2::BF16 | hwcap2::RNG;
        assert_eq!(
            arm64_ami_cpu_caps_mask(&feats(g3_hwcap, g3_hwcap2)),
            GRAVITON3_SET
        );
        let v2_hwcap2 = g3_hwcap2 | hwcap2::SVE2 | hwcap2::BTI | hwcap2::MTE;
        assert_eq!(
            arm64_ami_cpu_caps_mask(&feats(g3_hwcap, v2_hwcap2)),
            NEOVERSE_V2_SET
        );
    }

    #[test]
    fn ami_mask_uses_raw_features_not_guest_view() {
        let host = feats(hwcap::ASIMD | hwcap::SVE, hwcap2::SVE2);
        assert_eq!(
            arm64_ami_cpu_caps_mask(&host),
            ARM64_NEON | ARM64_SVE | ARM64_SVE2
        );
        assert_eq!(arm64_ami_cpu_caps_mask(&host.guest_view()), ARM64_NEON);
    }

    #[test]
    fn ami_mask_ignores_unrelated_bits() {
        let used_hwcap = hwcap::ASIMD | hwcap::AES | hwcap::ATOMICS | hwcap::ASIMDDP | hwcap::SVE;
        let used_hwcap2 = hwcap2::BF16 | hwcap2::SVE2;
        let mut f = feats(!used_hwcap, !used_hwcap2);
        f.id_aa64isar0 = u64::MAX;
        f.id_aa64pfr0 = u64::MAX;
        f.dczid_el0 = u32::MAX;
        f.ctr_el0 = u32::MAX;
        assert_eq!(arm64_ami_cpu_caps_mask(&f), 0);
        assert_eq!(
            arm64_ami_cpu_caps_mask(&feats(u64::MAX, u64::MAX)),
            NEOVERSE_V2_SET
        );
    }

    #[test]
    fn dczid_decoding() {
        assert_eq!(decode_dczid_block_bytes(0x10 | 4), None, "DZP=1");
        assert_eq!(decode_dczid_block_bytes(0x10), None, "DZP=1, BS=0");
        assert_eq!(decode_dczid_block_bytes(4), Some(64));
        assert_eq!(decode_dczid_block_bytes(5), Some(128));
        assert_eq!(decode_dczid_block_bytes(0), Some(4));
        assert_eq!(decode_dczid_block_bytes(9), Some(2048));
        assert_eq!(decode_dczid_block_bytes(0xF), Some(4 << 15));
        // RES0 bits above DZP are ignored.
        assert_eq!(decode_dczid_block_bytes(0xFFFF_FFE4), Some(64));
    }

    #[test]
    fn ctr_line_decoding() {
        // DminLine=4, IminLine=4 (64 B lines), IDC/DIC set.
        let ctr64 = 0xB444_C004;
        assert_eq!(decode_ctr_dminline_bytes(ctr64), 64);
        assert_eq!(decode_ctr_iminline_bytes(ctr64), 64);
        // DminLine=5 (128 B), IminLine=4 (64 B).
        let ctr128 = 0x8445_C004;
        assert_eq!(decode_ctr_dminline_bytes(ctr128), 128);
        assert_eq!(decode_ctr_iminline_bytes(ctr128), 64);
        assert_eq!(decode_ctr_dminline_bytes(5 << 16), 128);
        assert_eq!(decode_ctr_iminline_bytes(5), 128);
        assert_eq!(decode_ctr_dminline_bytes(0), 4);
        assert_eq!(decode_ctr_iminline_bytes(0), 4);
        assert_eq!(decode_ctr_dminline_bytes(u32::MAX), 131_072);
        assert_eq!(decode_ctr_iminline_bytes(u32::MAX), 131_072);
    }
}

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

#[cfg(test)]
mod x86_64_host_info_tests {
    use super::ami_caps::*;
    use super::*;

    const X86_BASELINE: u64 = X86_SSE4_2 | X86_AES_NI | X86_PCLMULQDQ | X86_AVX2;
    const X86_AVX512_AI: u64 = X86_BASELINE | X86_AVX512F | X86_AVX512_VNNI | X86_AVX512_BF16;
    const X86_ALL: u64 = X86_AVX512_AI | X86_AMX_TILE;

    #[test]
    fn x86_ami_cap_bits_match_rvisor_infra_ami() {
        // Canonical values from `rvisor_infra_ami::cpu_caps`.
        assert_eq!(X86_SSE4_2, 1 << 0);
        assert_eq!(X86_AES_NI, 1 << 1);
        assert_eq!(X86_PCLMULQDQ, 1 << 2);
        assert_eq!(X86_AVX2, 1 << 3);
        assert_eq!(X86_AVX512F, 1 << 4);
        assert_eq!(X86_AVX512_VNNI, 1 << 5);
        assert_eq!(X86_AVX512_BF16, 1 << 6);
        assert_eq!(X86_AMX_TILE, 1 << 7);
        assert_eq!(X86_BASELINE, 0x0F);
        assert_eq!(X86_AVX512_AI, 0x7F);
        assert_eq!(X86_ALL, 0xFF);
    }

    #[test]
    fn x86_ami_mask_is_zero_without_features() {
        assert_eq!(x86_64_ami_cpu_caps_mask(&X86_64CpuFeatures::default()), 0);
    }

    #[test]
    fn x86_ami_mask_maps_each_cpuid_bit() {
        let cases: [(X86_64CpuFeatures, u64, &str); 8] = [
            (
                X86_64CpuFeatures {
                    leaf1_ecx: 1 << 20,
                    ..X86_64CpuFeatures::default()
                },
                X86_SSE4_2,
                "leaf1_ecx[20] SSE4.2",
            ),
            (
                X86_64CpuFeatures {
                    leaf1_ecx: 1 << 25,
                    ..X86_64CpuFeatures::default()
                },
                X86_AES_NI,
                "leaf1_ecx[25] AES-NI",
            ),
            (
                X86_64CpuFeatures {
                    leaf1_ecx: 1 << 1,
                    ..X86_64CpuFeatures::default()
                },
                X86_PCLMULQDQ,
                "leaf1_ecx[1] PCLMULQDQ",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_ebx: 1 << 5,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX2,
                "leaf7_ebx[5] AVX2",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_ebx: 1 << 16,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX512F,
                "leaf7_ebx[16] AVX512F",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_ecx: 1 << 11,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX512_VNNI,
                "leaf7_ecx[11] AVX512_VNNI",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_1_eax: 1 << 5,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX512_BF16,
                "leaf7_1_eax[5] AVX512_BF16",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_edx: 1 << 24,
                    ..X86_64CpuFeatures::default()
                },
                X86_AMX_TILE,
                "leaf7_edx[24] AMX_TILE",
            ),
        ];
        for (features, want, label) in cases {
            assert_eq!(x86_64_ami_cpu_caps_mask(&features), want, "{label}");
        }
    }

    #[test]
    fn x86_ami_mask_zen3_zen4_sapphire_rapids() {
        let zen3 = X86_64CpuFeatures {
            vendor_id: *b"AuthenticAMD",
            leaf1_ecx: (1 << 1) | (1 << 20) | (1 << 25) | (1 << 27) | (1 << 28),
            leaf7_ebx: (1 << 0) | (1 << 5),
            ext_leaf1_edx: 1 << 27,
            xcr0: 0x7,
            ..X86_64CpuFeatures::default()
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&zen3), X86_BASELINE);

        let zen4 = X86_64CpuFeatures {
            leaf7_ebx: zen3.leaf7_ebx | (1 << 16),
            leaf7_ecx: 1 << 11,
            leaf7_1_eax: 1 << 5,
            xcr0: 0xE7,
            ..zen3
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&zen4), X86_AVX512_AI);

        let sapphire_rapids = X86_64CpuFeatures {
            vendor_id: *b"GenuineIntel",
            leaf7_edx: 1 << 24,
            ..zen4
        };
        assert_eq!(
            x86_64_ami_cpu_caps_mask(&sapphire_rapids),
            X86_AVX512_AI | X86_AMX_TILE
        );
    }

    #[test]
    fn x86_ami_mask_uses_raw_features_not_guest_view() {
        let host = X86_64CpuFeatures {
            leaf1_ecx: (1 << 1) | (1 << 20) | (1 << 25) | (1 << 27) | (1 << 28),
            leaf7_ebx: (1 << 5) | (1 << 16),
            leaf7_ecx: 1 << 11,
            leaf7_edx: 1 << 24, // AMX_TILE (hidden from guest_view)
            leaf7_1_eax: 1 << 5,
            // Linux omits XTILE_DATA from default XCR0; raw mask still reports AMX_TILE.
            xcr0: 0xE7,
            ..X86_64CpuFeatures::default()
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&host), X86_ALL);
        assert_eq!(x86_64_ami_cpu_caps_mask(&host.guest_view()), X86_AVX512_AI);
    }

    #[test]
    fn x86_ami_mask_ignores_unrelated_bits() {
        let used_leaf1_ecx = (1 << 1) | (1 << 20) | (1 << 25);
        let used_leaf7_ebx = (1 << 5) | (1 << 16);
        let used_leaf7_ecx = 1 << 11;
        let used_leaf7_edx = 1 << 24;
        let used_leaf7_1_eax = 1 << 5;
        let f = X86_64CpuFeatures {
            vendor_id: [0xFF; 12],
            leaf1_ecx: !used_leaf1_ecx,
            leaf1_edx: u32::MAX,
            leaf7_ebx: !used_leaf7_ebx,
            leaf7_ecx: !used_leaf7_ecx,
            leaf7_edx: !used_leaf7_edx,
            leaf7_1_eax: !used_leaf7_1_eax,
            ext_leaf1_ecx: u32::MAX,
            ext_leaf1_edx: u32::MAX,
            phys_addr_bits: u8::MAX,
            virt_addr_bits: u8::MAX,
            clflush_size: u8::MAX,
            _pad: u8::MAX,
            xcr0: u64::MAX,
            reserved: [u64::MAX; 2],
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&f), 0);

        let all_ones = X86_64CpuFeatures {
            leaf1_ecx: u32::MAX,
            leaf1_edx: u32::MAX,
            leaf7_ebx: u32::MAX,
            leaf7_ecx: u32::MAX,
            leaf7_edx: u32::MAX,
            leaf7_1_eax: u32::MAX,
            ext_leaf1_ecx: u32::MAX,
            ext_leaf1_edx: u32::MAX,
            xcr0: u64::MAX,
            ..X86_64CpuFeatures::default()
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&all_ones), X86_ALL);
    }

    #[test]
    fn clflush_line_bytes_decoding() {
        assert_eq!(decode_clflush_line_bytes(0), 0);
        assert_eq!(decode_clflush_line_bytes(1), 8);
        assert_eq!(decode_clflush_line_bytes(8), 64);
        assert_eq!(decode_clflush_line_bytes(16), 128);
        assert_eq!(decode_clflush_line_bytes(u8::MAX), 2040);
    }

    const V2_LEAF1_ECX_BITS: [u32; 6] = [0, 9, 13, 19, 20, 23];
    const V2_EXT_LEAF1_ECX_BITS: [u32; 1] = [0];

    const V3_LEAF1_ECX_BITS: [u32; 5] = [12, 22, 27, 28, 29];
    const V3_LEAF7_EBX_BITS: [u32; 3] = [3, 5, 8];
    const V3_EXT_LEAF1_ECX_BITS: [u32; 1] = [5];
    const V3_XCR0_BITS: [u32; 2] = [1, 2];

    const V4_LEAF7_EBX_BITS: [u32; 5] = [16, 17, 28, 30, 31];
    const V4_XCR0_BITS: [u32; 3] = [5, 6, 7];

    fn mask_u32(bits: &[u32]) -> u32 {
        let mut mask = 0;
        for &bit in bits {
            mask |= 1u32 << bit;
        }
        mask
    }

    fn mask_u64(bits: &[u32]) -> u64 {
        let mut mask = 0;
        for &bit in bits {
            mask |= 1u64 << bit;
        }
        mask
    }

    fn synthetic_v1() -> X86_64CpuFeatures {
        X86_64CpuFeatures::default()
    }

    fn synthetic_v2() -> X86_64CpuFeatures {
        X86_64CpuFeatures {
            leaf1_ecx: mask_u32(&V2_LEAF1_ECX_BITS),
            ext_leaf1_ecx: mask_u32(&V2_EXT_LEAF1_ECX_BITS),
            ..synthetic_v1()
        }
    }

    fn synthetic_v3() -> X86_64CpuFeatures {
        let mut f = synthetic_v2();
        f.leaf1_ecx |= mask_u32(&V3_LEAF1_ECX_BITS);
        f.leaf7_ebx |= mask_u32(&V3_LEAF7_EBX_BITS);
        f.ext_leaf1_ecx |= mask_u32(&V3_EXT_LEAF1_ECX_BITS);
        f.xcr0 |= mask_u64(&V3_XCR0_BITS);
        f
    }

    fn synthetic_v4() -> X86_64CpuFeatures {
        let mut f = synthetic_v3();
        f.leaf7_ebx |= mask_u32(&V4_LEAF7_EBX_BITS);
        f.xcr0 |= mask_u64(&V4_XCR0_BITS);
        f
    }

    #[test]
    fn x86_64_microarch_level_synthetic_levels() {
        assert_eq!(x86_64_microarch_level(&synthetic_v1()), 1);
        assert_eq!(x86_64_microarch_level(&synthetic_v2()), 2);
        assert_eq!(x86_64_microarch_level(&synthetic_v3()), 3);
        assert_eq!(x86_64_microarch_level(&synthetic_v4()), 4);
    }

    #[test]
    fn x86_64_microarch_level_drops_on_any_missing_bit() {
        let v2 = synthetic_v2();
        for bit in V2_LEAF1_ECX_BITS {
            let mut f = v2;
            f.leaf1_ecx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 1, "v2 missing leaf1_ecx[{bit}]");
        }
        for bit in V2_EXT_LEAF1_ECX_BITS {
            let mut f = v2;
            f.ext_leaf1_ecx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                1,
                "v2 missing ext_leaf1_ecx[{bit}]"
            );
        }

        let v3 = synthetic_v3();
        for bit in V3_LEAF1_ECX_BITS {
            let mut f = v3;
            f.leaf1_ecx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 2, "v3 missing leaf1_ecx[{bit}]");
        }
        for bit in V3_LEAF7_EBX_BITS {
            let mut f = v3;
            f.leaf7_ebx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 2, "v3 missing leaf7_ebx[{bit}]");
        }
        for bit in V3_EXT_LEAF1_ECX_BITS {
            let mut f = v3;
            f.ext_leaf1_ecx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                2,
                "v3 missing ext_leaf1_ecx[{bit}]"
            );
        }
        for bit in V3_XCR0_BITS {
            let mut f = v3;
            f.xcr0 &= !(1u64 << bit);
            assert_eq!(x86_64_microarch_level(&f), 2, "v3 missing xcr0[{bit}]");
        }

        let v4 = synthetic_v4();
        for bit in V4_LEAF7_EBX_BITS {
            let mut f = v4;
            f.leaf7_ebx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 3, "v4 missing leaf7_ebx[{bit}]");
        }
        for bit in V4_XCR0_BITS {
            let mut f = v4;
            f.xcr0 &= !(1u64 << bit);
            assert_eq!(x86_64_microarch_level(&f), 3, "v4 missing xcr0[{bit}]");
        }

        // Clearing a lower-level bit from a higher-level feature set drops below that lower level.
        for bit in V2_LEAF1_ECX_BITS {
            let mut f = v4;
            f.leaf1_ecx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                1,
                "v4 missing v2 leaf1_ecx[{bit}]"
            );
        }
        for bit in V3_LEAF7_EBX_BITS {
            let mut f = v4;
            f.leaf7_ebx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                2,
                "v4 missing v3 leaf7_ebx[{bit}]"
            );
        }
    }

    #[test]
    fn x86_64_microarch_level_preserved_by_guest_view() {
        for (features, want) in [
            (synthetic_v1(), 1),
            (synthetic_v2(), 2),
            (synthetic_v3(), 3),
            (synthetic_v4(), 4),
        ] {
            assert_eq!(
                x86_64_microarch_level(&features.guest_view()),
                want,
                "guest_view() changed microarch level for synthetic v{want}"
            );
        }
    }
}
