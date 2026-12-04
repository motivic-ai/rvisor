//! Host CPU feature probing on Linux arm64 and portable arm64 feature decoders.

use rvisor_kernel_arch::arm64::{CpuFeatures as Arm64CpuFeatures, hwcap, hwcap2};

use super::ami_caps;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod probe {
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
    const AT_PAGESZ: u64 = 6;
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

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use probe::{arm64_host_info, guest_pac_keys_disabled, host_cpu_features};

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
