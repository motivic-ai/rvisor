//! Host CPU feature probing on Linux (`aarch64` and `x86_64`).

#[cfg(target_arch = "aarch64")]
mod imp {
    //! Host CPU description on Linux arm64: what the host kernel tells this process in `AT_HWCAP` /
    //! `AT_HWCAP2`, and the ID and cache registers a guest on this host reads directly.

    use core::arch::asm;

    use rvisor_kernel_arch::arm64::CpuFeatures;

    use crate::sys;

    const AT_HWCAP: u64 = 16;
    const AT_HWCAP2: u64 = 26;
    const HWCAP_CPUID: u64 = 1 << 11;
    const HWCAP_PACA: u64 = 1 << 30;
    const PR_PAC_GET_ENABLED_KEYS: usize = 61;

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
}

#[cfg(target_arch = "x86_64")]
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
    }
}

pub use imp::*;
