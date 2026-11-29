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
