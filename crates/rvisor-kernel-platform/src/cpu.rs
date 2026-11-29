//! Host CPU description on Linux arm64: what the host kernel tells this process in `AT_HWCAP` /
//! `AT_HWCAP2`, and the ID and cache registers a guest on this host reads directly.

use core::arch::asm;

use rvisor_kernel_arch::arm64::CpuFeatures;

const AT_HWCAP: u64 = 16;
const AT_HWCAP2: u64 = 26;
const HWCAP_CPUID: u64 = 1 << 11;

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
    let (hwcap, hwcap2) = auxv_hwcaps();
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

fn auxv_hwcaps() -> (u64, u64) {
    let auxv = std::fs::read("/proc/self/auxv").unwrap_or_default();
    let (mut hw, mut hw2) = (0, 0);
    for e in auxv.as_chunks::<16>().0 {
        let key = u64::from_le_bytes(e[..8].try_into().unwrap());
        let val = u64::from_le_bytes(e[8..].try_into().unwrap());
        match key {
            AT_HWCAP => hw = val,
            AT_HWCAP2 => hw2 = val,
            _ => {}
        }
    }
    (hw, hw2)
}
