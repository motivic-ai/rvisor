//! Integration tests for Linux arm64 KVM [`Machine`] / [`MachineArch`].
//!
//! On hosts without `/dev/kvm` or arm64 KVM GICv3/PSCI support, each KVM test
//! skips cleanly with a printed reason.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use core::arch::global_asm;
use core::ffi::{c_int, c_long};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Host, PlatformError, RegionId};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{
    BackingEntry, BackingRegistry, DirtyPage, GuestRam, Kicker, Kvm, LinuxHost, Machine,
    MachineArch, MissingWatch, RegionKind, SystemEvent, VmExit, dirty_page_bytes,
};

const RAM_GPA: u64 = 0x4000_0000;
// Disjoint second slot GPA aligned to 4 KiB, 16 KiB, and 64 KiB host page sizes.
const SLOT1_GPA: u64 = 0x5000_0000;
// Multiple of 4 KiB, 16 KiB, and 64 KiB host page sizes.
const RAM_LEN: usize = 64 * 1024;
const GIC_DIST_GPA: u64 = 0x0800_0000;
const GIC_REDIST_GPA: u64 = 0x080a_0000;
const IPA_BITS: u8 = 40;
const MMIO_A: u64 = 0x0900_0000;
const MMIO_B: u64 = 0x0900_1000;
const NISV_FAULT_GPA: u64 = 0x0a00_0120;

const EFD_CLOEXEC: c_int = 0x80000;
const EFD_NONBLOCK: c_int = 0x800;
const SYS_MEMFD_CREATE: c_long = 279;
const MFD_CLOEXEC: c_long = 0x0001;
const MFD_HUGETLB: c_long = 0x0004;
const MFD_HUGE_2MB: c_long = 21 << 26;

const DEFAULT_VM_CFG: Arm64VmConfig = Arm64VmConfig {
    ipa_bits: IPA_BITS,
    gic_dist_addr: GIC_DIST_GPA,
    gic_redist_addr: GIC_REDIST_GPA,
};

unsafe extern "C" {
    fn eventfd(initval: u32, flags: c_int) -> c_int;
    fn syscall(num: c_long, ...) -> c_long;
}

fn new_eventfd(nonblock: bool) -> OwnedFd {
    let flags = if nonblock {
        EFD_CLOEXEC | EFD_NONBLOCK
    } else {
        EFD_CLOEXEC
    };
    // SAFETY: `eventfd(2)` takes integer flags and returns a new fd or `-1`.
    let raw = unsafe { eventfd(0, flags) };
    assert!(
        raw >= 0,
        "eventfd failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw` is a freshly created valid owned file descriptor.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

global_asm!(
    ".pushsection .text.rvisor_kvm_machine_arm64_guests, \"ax\", @progbits",
    ".balign 4",
    // x0 = MMIO_A. Writes 1, 4, and 8 bytes then powers off via PSCI SYSTEM_OFF.
    ".globl __rvisor_kvm_machine_arm64_mmio_write_start",
    ".hidden __rvisor_kvm_machine_arm64_mmio_write_start",
    ".globl __rvisor_kvm_machine_arm64_mmio_write_end",
    ".hidden __rvisor_kvm_machine_arm64_mmio_write_end",
    "__rvisor_kvm_machine_arm64_mmio_write_start:",
    "mov w1, #0x42",
    "strb w1, [x0]",
    "add x2, x0, #4",
    "movz w3, #0x5678",
    "movk w3, #0x1234, lsl #16",
    "str w3, [x2]",
    "add x4, x0, #8",
    "movz x5, #0x0708",
    "movk x5, #0x0506, lsl #16",
    "movk x5, #0x0304, lsl #32",
    "movk x5, #0x0102, lsl #48",
    "str x5, [x4]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_mmio_write_end:",
    // x0 = MMIO_A. Reads 4 bytes from [x0], writes them back to [x0 + 0x1000], then powers off.
    ".globl __rvisor_kvm_machine_arm64_mmio_read_start",
    ".hidden __rvisor_kvm_machine_arm64_mmio_read_start",
    ".globl __rvisor_kvm_machine_arm64_mmio_read_end",
    ".hidden __rvisor_kvm_machine_arm64_mmio_read_end",
    "__rvisor_kvm_machine_arm64_mmio_read_start:",
    "ldr w1, [x0]",
    "add x2, x0, #0x1000",
    "str w1, [x2]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_mmio_read_end:",
    // Invokes PSCI 0.2 SYSTEM_OFF (0x8400_0008).
    ".globl __rvisor_kvm_machine_arm64_psci_shutdown_start",
    ".hidden __rvisor_kvm_machine_arm64_psci_shutdown_start",
    ".globl __rvisor_kvm_machine_arm64_psci_shutdown_end",
    ".hidden __rvisor_kvm_machine_arm64_psci_shutdown_end",
    "__rvisor_kvm_machine_arm64_psci_shutdown_start:",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_psci_shutdown_end:",
    // x0 = flag GPA in guest RAM. Publishes 1 at [x0], then spins forever.
    ".globl __rvisor_kvm_machine_arm64_spin_start",
    ".hidden __rvisor_kvm_machine_arm64_spin_start",
    ".globl __rvisor_kvm_machine_arm64_spin_end",
    ".hidden __rvisor_kvm_machine_arm64_spin_end",
    "__rvisor_kvm_machine_arm64_spin_start:",
    "mov w1, #1",
    "stlrb w1, [x0]",
    "b .",
    "__rvisor_kvm_machine_arm64_spin_end:",
    // x0 = param GPA: [0]=target_mpidr, [8]=entry_gpa, [16]=context_id, [24]=report_mmio_gpa.
    // Calls PSCI CPU_ON (0xC400_0003) and writes the PSCI return value to report_mmio_gpa.
    ".globl __rvisor_kvm_machine_arm64_cpu_on_boot_start",
    ".hidden __rvisor_kvm_machine_arm64_cpu_on_boot_start",
    ".globl __rvisor_kvm_machine_arm64_cpu_on_boot_end",
    ".hidden __rvisor_kvm_machine_arm64_cpu_on_boot_end",
    "__rvisor_kvm_machine_arm64_cpu_on_boot_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "ldr x3, [x0, #16]",
    "ldr x19, [x0, #24]",
    "movz x0, #0x0003",
    "movk x0, #0xc400, lsl #16",
    "hvc #0",
    "str x0, [x19]",
    "b .",
    "__rvisor_kvm_machine_arm64_cpu_on_boot_end:",
    // Secondary vCPU entry: writes context id in x0 to MMIO_A (0x0900_0000).
    ".globl __rvisor_kvm_machine_arm64_cpu_on_secondary_start",
    ".hidden __rvisor_kvm_machine_arm64_cpu_on_secondary_start",
    ".globl __rvisor_kvm_machine_arm64_cpu_on_secondary_end",
    ".hidden __rvisor_kvm_machine_arm64_cpu_on_secondary_end",
    "__rvisor_kvm_machine_arm64_cpu_on_secondary_start:",
    "movz x1, #0x0900, lsl #16",
    "str x0, [x1]",
    "b .",
    "__rvisor_kvm_machine_arm64_cpu_on_secondary_end:",
    // x0 = VBAR_EL1 (2 KiB aligned). Configures vGICv3 for SPI 0 (INTID 32), unmasks IRQs,
    // signals ready with an MMIO write to MMIO_B (0x0900_1000), and waits in wfi.
    ".globl __rvisor_kvm_machine_arm64_irqfd_main_start",
    ".hidden __rvisor_kvm_machine_arm64_irqfd_main_start",
    ".globl __rvisor_kvm_machine_arm64_irqfd_main_end",
    ".hidden __rvisor_kvm_machine_arm64_irqfd_main_end",
    "__rvisor_kvm_machine_arm64_irqfd_main_start:",
    "msr vbar_el1, x0",
    "isb",
    // Wake redistributor 0 (`GICR_WAKER` at GIC_REDIST_GPA + 0x14).
    "movz x2, #0x080a, lsl #16",
    "ldr w4, [x2, #0x14]",
    "bic w4, w4, #2",
    "str w4, [x2, #0x14]",
    "1:",
    "ldr w4, [x2, #0x14]",
    "tbnz w4, #2, 1b",
    // Distributor at GIC_DIST_GPA (0x0800_0000): SPI 0 (INTID 32) Group 1, edge-triggered,
    // routed to this vCPU's MPIDR, enabled, with ARE_NS | EnableGrp1A.
    "movz x1, #0x0800, lsl #16",
    "mov w4, #1",
    "str w4, [x1, #0x084]",
    "str wzr, [x1, #0x420]",
    "mov w4, #2",
    "str w4, [x1, #0xc08]",
    "mrs x5, mpidr_el1",
    "movz x6, #0xffff",
    "movk x6, #0x00ff, lsl #16",
    "movk x6, #0x00ff, lsl #32",
    "and x5, x5, x6",
    "movz x7, #0x6100",
    "add x7, x1, x7",
    "str x5, [x7]",
    "mov w4, #1",
    "str w4, [x1, #0x104]",
    "mov w4, #0x12",
    "str w4, [x1, #0x000]",
    "dsb sy",
    // GICv3 CPU system register interface: ICC_SRE_EL1, ICC_PMR_EL1, ICC_IGRPEN1_EL1.
    "mov x4, #1",
    "msr S3_0_C12_C12_5, x4",
    "isb",
    "mov x4, #0xff",
    "msr S3_0_C4_C6_0, x4",
    "isb",
    "mov x4, #1",
    "msr S3_0_C12_C12_7, x4",
    "isb",
    // Unmask IRQs, signal ready at MMIO_B (0x0900_1000), wait in wfi.
    "msr daifclr, #2",
    "isb",
    "movz x3, #0x1000",
    "movk x3, #0x0900, lsl #16",
    "mov w4, #1",
    "str w4, [x3]",
    "2:",
    "wfi",
    "b 2b",
    "__rvisor_kvm_machine_arm64_irqfd_main_end:",
    // EL1h IRQ vector entry (placed at VBAR_EL1 + 0x280):
    // reads ICC_IAR1_EL1, writes INTID to MMIO_A, writes ICC_EOIR1_EL1, powers off.
    ".globl __rvisor_kvm_machine_arm64_irqfd_irq_handler_start",
    ".hidden __rvisor_kvm_machine_arm64_irqfd_irq_handler_start",
    ".globl __rvisor_kvm_machine_arm64_irqfd_irq_handler_end",
    ".hidden __rvisor_kvm_machine_arm64_irqfd_irq_handler_end",
    "__rvisor_kvm_machine_arm64_irqfd_irq_handler_start:",
    "mrs x0, S3_0_C12_C12_0",
    "movz x1, #0x0900, lsl #16",
    "str w0, [x1]",
    "msr S3_0_C12_C12_1, x0",
    "isb",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_irqfd_irq_handler_end:",
    // EL1h synchronous vector fallback (placed at VBAR_EL1 + 0x200) for diagnostics.
    ".globl __rvisor_kvm_machine_arm64_irqfd_sync_handler_start",
    ".hidden __rvisor_kvm_machine_arm64_irqfd_sync_handler_start",
    ".globl __rvisor_kvm_machine_arm64_irqfd_sync_handler_end",
    ".hidden __rvisor_kvm_machine_arm64_irqfd_sync_handler_end",
    "__rvisor_kvm_machine_arm64_irqfd_sync_handler_start:",
    "mrs x0, esr_el1",
    "movz x1, #0x2000",
    "movk x1, #0x0900, lsl #16",
    "str x0, [x1]",
    "b .",
    "__rvisor_kvm_machine_arm64_irqfd_sync_handler_end:",
    // x0 = MMIO_A. Writes 4 bytes to [x0] (absorbed by ioeventfd), then 4 bytes to [x0 + 0x1000]
    // (exits to host), then powers off.
    ".globl __rvisor_kvm_machine_arm64_ioeventfd_start",
    ".hidden __rvisor_kvm_machine_arm64_ioeventfd_start",
    ".globl __rvisor_kvm_machine_arm64_ioeventfd_end",
    ".hidden __rvisor_kvm_machine_arm64_ioeventfd_end",
    "__rvisor_kvm_machine_arm64_ioeventfd_start:",
    "mov w1, #0x77",
    "str w1, [x0]",
    "add x2, x0, #0x1000",
    "mov w3, #0x55",
    "str w3, [x2]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_ioeventfd_end:",
    // x0 = param GPA holding 29 u64s: [0..224] for x1..x28, [224] for TPIDR_EL1.
    // Loads all of them, exits with an MMIO write to MMIO_B, then writes each back to MMIO_A + offset.
    ".globl __rvisor_kvm_machine_arm64_gprs_sysreg_start",
    ".hidden __rvisor_kvm_machine_arm64_gprs_sysreg_start",
    ".globl __rvisor_kvm_machine_arm64_gprs_sysreg_end",
    ".hidden __rvisor_kvm_machine_arm64_gprs_sysreg_end",
    "__rvisor_kvm_machine_arm64_gprs_sysreg_start:",
    "movz x29, #0x1000",
    "movk x29, #0x0900, lsl #16",
    "movz x30, #0x0900, lsl #16",
    "ldr x1, [x0, #224]",
    "msr tpidr_el1, x1",
    "isb",
    "ldp x1, x2, [x0, #0]",
    "ldp x3, x4, [x0, #16]",
    "ldp x5, x6, [x0, #32]",
    "ldp x7, x8, [x0, #48]",
    "ldp x9, x10, [x0, #64]",
    "ldp x11, x12, [x0, #80]",
    "ldp x13, x14, [x0, #96]",
    "ldp x15, x16, [x0, #112]",
    "ldp x17, x18, [x0, #128]",
    "ldp x19, x20, [x0, #144]",
    "ldp x21, x22, [x0, #160]",
    "ldp x23, x24, [x0, #176]",
    "ldp x25, x26, [x0, #192]",
    "ldp x27, x28, [x0, #208]",
    "str wzr, [x29]",
    "str x1, [x30, #0]",
    "str x2, [x30, #8]",
    "str x3, [x30, #16]",
    "str x4, [x30, #24]",
    "str x5, [x30, #32]",
    "str x6, [x30, #40]",
    "str x7, [x30, #48]",
    "str x8, [x30, #56]",
    "str x9, [x30, #64]",
    "str x10, [x30, #72]",
    "str x11, [x30, #80]",
    "str x12, [x30, #88]",
    "str x13, [x30, #96]",
    "str x14, [x30, #104]",
    "str x15, [x30, #112]",
    "str x16, [x30, #120]",
    "str x17, [x30, #128]",
    "str x18, [x30, #136]",
    "str x19, [x30, #144]",
    "str x20, [x30, #152]",
    "str x21, [x30, #160]",
    "str x22, [x30, #168]",
    "str x23, [x30, #176]",
    "str x24, [x30, #184]",
    "str x25, [x30, #192]",
    "str x26, [x30, #200]",
    "str x27, [x30, #208]",
    "str x28, [x30, #216]",
    "mrs x1, tpidr_el1",
    "str x1, [x30, #224]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_gprs_sysreg_end:",
    // x0 = MMIO_A. Writes 0x11 to MMIO_A, then 0x22 to MMIO_B, then powers off.
    ".globl __rvisor_kvm_machine_arm64_two_stores_start",
    ".hidden __rvisor_kvm_machine_arm64_two_stores_start",
    ".globl __rvisor_kvm_machine_arm64_two_stores_end",
    ".hidden __rvisor_kvm_machine_arm64_two_stores_end",
    "__rvisor_kvm_machine_arm64_two_stores_start:",
    "mov w1, #0x11",
    "str w1, [x0]",
    "add x2, x0, #0x1000",
    "mov w3, #0x22",
    "str w3, [x2]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_two_stores_end:",
    // x0 = MMIO_A. Writes CNTFRQ_EL0 to [x0], CNTVCT_EL0 to [x0 + 8], then CNTVCT_EL0 to [x0 + 0x1000].
    ".globl __rvisor_kvm_machine_arm64_counter_start",
    ".hidden __rvisor_kvm_machine_arm64_counter_start",
    ".globl __rvisor_kvm_machine_arm64_counter_end",
    ".hidden __rvisor_kvm_machine_arm64_counter_end",
    "__rvisor_kvm_machine_arm64_counter_start:",
    "mrs x1, cntfrq_el0",
    "str x1, [x0]",
    "isb",
    "mrs x2, cntvct_el0",
    "str x2, [x0, #8]",
    "isb",
    "mrs x3, cntvct_el0",
    "add x4, x0, #0x1000",
    "str x3, [x4]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_counter_end:",
    // x0 = VBAR_EL1. Enables PPI 27 and CPU interface, arms virtual timer ~2 s ahead,
    // unmasks IRQs, signals ready at MMIO_B, and waits in wfi.
    ".globl __rvisor_kvm_machine_arm64_vtimer_armed_start",
    ".hidden __rvisor_kvm_machine_arm64_vtimer_armed_start",
    ".globl __rvisor_kvm_machine_arm64_vtimer_armed_end",
    ".hidden __rvisor_kvm_machine_arm64_vtimer_armed_end",
    "__rvisor_kvm_machine_arm64_vtimer_armed_start:",
    "msr vbar_el1, x0",
    "isb",
    // Wake redistributor 0 (GIC_REDIST_GPA = 0x080a_0000).
    "movz x2, #0x080a, lsl #16",
    "ldr w4, [x2, #0x14]",
    "bic w4, w4, #2",
    "str w4, [x2, #0x14]",
    "1:",
    "ldr w4, [x2, #0x14]",
    "tbnz w4, #2, 1b",
    // Enable distributor (ARE_NS | EnableGrp1NS): KVM's vGICv3 gates PPI delivery on dist->enabled too.
    "movz x1, #0x0800, lsl #16",
    "mov w4, #0x12",
    "str w4, [x1, #0x000]",
    // SGI frame at 0x080b_0000: PPI 27 Group 1, priority 0, enabled.
    "movz x3, #0x080b, lsl #16",
    "movz w4, #0x0800, lsl #16",
    "str w4, [x3, #0x080]",
    "str wzr, [x3, #0x418]",
    "str w4, [x3, #0x100]",
    "dsb sy",
    // CPU interface: ICC_SRE_EL1, ICC_PMR_EL1, ICC_IGRPEN1_EL1.
    "mov x4, #1",
    "msr S3_0_C12_C12_5, x4",
    "isb",
    "mov x4, #0xff",
    "msr S3_0_C4_C6_0, x4",
    "isb",
    "mov x4, #1",
    "msr S3_0_C12_C12_7, x4",
    "isb",
    // Arm virtual timer for 2 seconds ahead.
    "mrs x4, cntfrq_el0",
    "lsl x4, x4, #1",
    "isb",
    "mrs x5, cntvct_el0",
    "add x5, x5, x4",
    "msr cntv_cval_el0, x5",
    "mov x4, #1",
    "msr cntv_ctl_el0, x4",
    "isb",
    // Unmask IRQs, signal ready at MMIO_B, then wait in wfi.
    "msr daifclr, #2",
    "isb",
    "movz x6, #0x1000",
    "movk x6, #0x0900, lsl #16",
    "mov w4, #1",
    "str w4, [x6]",
    "2:",
    "wfi",
    "b 2b",
    "__rvisor_kvm_machine_arm64_vtimer_armed_end:",
    // x0 = VBAR_EL1. Enables PPI 27 and CPU interface with IRQs masked, sets CVAL in the past,
    // waits for ISTATUS, exits at MMIO_B, then unmasks IRQs and waits in wfi.
    ".globl __rvisor_kvm_machine_arm64_vtimer_asserted_start",
    ".hidden __rvisor_kvm_machine_arm64_vtimer_asserted_start",
    ".globl __rvisor_kvm_machine_arm64_vtimer_asserted_end",
    ".hidden __rvisor_kvm_machine_arm64_vtimer_asserted_end",
    "__rvisor_kvm_machine_arm64_vtimer_asserted_start:",
    "msr daifset, #2",
    "msr vbar_el1, x0",
    "isb",
    "movz x2, #0x080a, lsl #16",
    "ldr w4, [x2, #0x14]",
    "bic w4, w4, #2",
    "str w4, [x2, #0x14]",
    "1:",
    "ldr w4, [x2, #0x14]",
    "tbnz w4, #2, 1b",
    // Enable distributor (ARE_NS | EnableGrp1NS) so KVM's vGICv3 delivers PPIs.
    "movz x1, #0x0800, lsl #16",
    "mov w4, #0x12",
    "str w4, [x1, #0x000]",
    "movz x3, #0x080b, lsl #16",
    "movz w4, #0x0800, lsl #16",
    "str w4, [x3, #0x080]",
    "str wzr, [x3, #0x418]",
    "str w4, [x3, #0x100]",
    "dsb sy",
    "mov x4, #1",
    "msr S3_0_C12_C12_5, x4",
    "isb",
    "mov x4, #0xff",
    "msr S3_0_C4_C6_0, x4",
    "isb",
    "mov x4, #1",
    "msr S3_0_C12_C12_7, x4",
    "isb",
    // Program CVAL = 0 (in the past) and enable timer while IRQs stay masked.
    "msr cntv_cval_el0, xzr",
    "mov x4, #1",
    "msr cntv_ctl_el0, x4",
    "isb",
    "2:",
    "mrs x4, cntv_ctl_el0",
    "tbz x4, #2, 2b",
    // Checkpoint exit with timer line asserted and IRQs masked.
    "movz x6, #0x1000",
    "movk x6, #0x0900, lsl #16",
    "mov w4, #1",
    "str w4, [x6]",
    // After restore: unmask IRQs and wait for delivery.
    "msr daifclr, #2",
    "isb",
    "3:",
    "wfi",
    "b 3b",
    "__rvisor_kvm_machine_arm64_vtimer_asserted_end:",
    // x0 = VBAR_EL1. Configures edge SPI 0 (INTID 32) with IRQs masked, writes 1 then 2 to MMIO_B
    // (host pulses irqfd between the two exits and saves after the second), then unmasks IRQs.
    ".globl __rvisor_kvm_machine_arm64_spi_pending_start",
    ".hidden __rvisor_kvm_machine_arm64_spi_pending_start",
    ".globl __rvisor_kvm_machine_arm64_spi_pending_end",
    ".hidden __rvisor_kvm_machine_arm64_spi_pending_end",
    "__rvisor_kvm_machine_arm64_spi_pending_start:",
    "msr daifset, #2",
    "msr vbar_el1, x0",
    "isb",
    "movz x2, #0x080a, lsl #16",
    "ldr w4, [x2, #0x14]",
    "bic w4, w4, #2",
    "str w4, [x2, #0x14]",
    "1:",
    "ldr w4, [x2, #0x14]",
    "tbnz w4, #2, 1b",
    "movz x1, #0x0800, lsl #16",
    "mov w4, #1",
    "str w4, [x1, #0x084]",
    "str wzr, [x1, #0x420]",
    "mov w4, #2",
    "str w4, [x1, #0xc08]",
    "mrs x5, mpidr_el1",
    "movz x6, #0xffff",
    "movk x6, #0x00ff, lsl #16",
    "movk x6, #0x00ff, lsl #32",
    "and x5, x5, x6",
    "movz x7, #0x6100",
    "add x7, x1, x7",
    "str x5, [x7]",
    "mov w4, #1",
    "str w4, [x1, #0x104]",
    "mov w4, #0x12",
    "str w4, [x1, #0x000]",
    "dsb sy",
    "mov x4, #1",
    "msr S3_0_C12_C12_5, x4",
    "isb",
    "mov x4, #0xff",
    "msr S3_0_C4_C6_0, x4",
    "isb",
    "mov x4, #1",
    "msr S3_0_C12_C12_7, x4",
    "isb",
    "movz x3, #0x1000",
    "movk x3, #0x0900, lsl #16",
    "mov w4, #1",
    "str w4, [x3]",
    "mov w4, #2",
    "str w4, [x3]",
    "msr daifclr, #2",
    "isb",
    "2:",
    "wfi",
    "b 2b",
    "__rvisor_kvm_machine_arm64_spi_pending_end:",
    // x0 = VBAR_EL1 (2 KiB aligned). Sets VBAR_EL1 and executes a load pair from
    // NISV_FAULT_GPA (0x0a00_0120), which lies outside every memory slot.
    ".globl __rvisor_kvm_machine_arm64_nisv_ldp_start",
    ".hidden __rvisor_kvm_machine_arm64_nisv_ldp_start",
    ".globl __rvisor_kvm_machine_arm64_nisv_ldp_end",
    ".hidden __rvisor_kvm_machine_arm64_nisv_ldp_end",
    "__rvisor_kvm_machine_arm64_nisv_ldp_start:",
    "msr vbar_el1, x0",
    "isb",
    "movz x3, #0x0120",
    "movk x3, #0x0a00, lsl #16",
    "ldp x1, x2, [x3]",
    "b .",
    "__rvisor_kvm_machine_arm64_nisv_ldp_end:",
    // EL1h synchronous vector entry (placed at VBAR_EL1 + 0x200):
    // writes ESR_EL1 to MMIO_A and FAR_EL1 to MMIO_A + 8, then powers off.
    ".globl __rvisor_kvm_machine_arm64_nisv_sync_handler_start",
    ".hidden __rvisor_kvm_machine_arm64_nisv_sync_handler_start",
    ".globl __rvisor_kvm_machine_arm64_nisv_sync_handler_end",
    ".hidden __rvisor_kvm_machine_arm64_nisv_sync_handler_end",
    "__rvisor_kvm_machine_arm64_nisv_sync_handler_start:",
    "mrs x1, esr_el1",
    "mrs x2, far_el1",
    "movz x3, #0x0900, lsl #16",
    "str x1, [x3]",
    "str x2, [x3, #8]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_nisv_sync_handler_end:",
    // x0 = param GPA: [0]=count, [8]=mmio_addr, [16+i*16]=(target_gpa, byte_val).
    // Writes each byte, writes 1 to mmio_addr, then powers off via PSCI SYSTEM_OFF.
    ".globl __rvisor_kvm_machine_arm64_dirty_write_list_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_write_list_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_write_list_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_write_list_end",
    "__rvisor_kvm_machine_arm64_dirty_write_list_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "add x3, x0, #16",
    "cbz x1, 2f",
    "1:",
    "ldr x4, [x3, #0]",
    "ldr w5, [x3, #8]",
    "strb w5, [x4]",
    "add x3, x3, #16",
    "subs x1, x1, #1",
    "b.ne 1b",
    "2:",
    "mov w4, #1",
    "strb w4, [x2]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_write_list_end:",
    // x0 = param GPA: [0]=start_gpa, [8]=stride, [16]=count, [24]=byte_val, [32]=mmio_addr.
    // Writes byte_val every stride bytes count times, signals 0xdd to mmio_addr, then powers off.
    ".globl __rvisor_kvm_machine_arm64_dirty_stride_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_stride_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_stride_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_stride_end",
    "__rvisor_kvm_machine_arm64_dirty_stride_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "ldr x3, [x0, #16]",
    "ldr w4, [x0, #24]",
    "ldr x5, [x0, #32]",
    "cbz x3, 2f",
    "1:",
    "strb w4, [x1]",
    "add x1, x1, x2",
    "subs x3, x3, #1",
    "b.ne 1b",
    "2:",
    "mov w6, #0xdd",
    "strb w6, [x5]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_stride_end:",
    // x0 = 8-byte-aligned GPA in guest RAM. Increments and stores a u64 counter forever.
    ".globl __rvisor_kvm_machine_arm64_dirty_spin_writer_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_spin_writer_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_spin_writer_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_spin_writer_end",
    "__rvisor_kvm_machine_arm64_dirty_spin_writer_start:",
    "mov x1, #0",
    "1:",
    "add x1, x1, #1",
    "stlr x1, [x0]",
    "b 1b",
    "__rvisor_kvm_machine_arm64_dirty_spin_writer_end:",
    // x0 = read-only slot GPA. Reads byte [x0], reports it to MMIO_A, stores 0x99 to [x0], shuts down.
    ".globl __rvisor_kvm_machine_arm64_dirty_ro_read_write_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_ro_read_write_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_ro_read_write_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_ro_read_write_end",
    "__rvisor_kvm_machine_arm64_dirty_ro_read_write_start:",
    "ldrb w1, [x0]",
    "movz x2, #0x0900, lsl #16",
    "strb w1, [x2]",
    "mov w3, #0x99",
    "strb w3, [x0]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_ro_read_write_end:",
    // x0 = target GPA. Repeatedly increments a byte at [x0] and signals 1 to MMIO_A.
    ".globl __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_end",
    "__rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_start:",
    "movz x2, #0x0900, lsl #16",
    "mov w1, #0",
    "mov w3, #1",
    "1:",
    "add w1, w1, #1",
    "strb w1, [x0]",
    "strb w3, [x2]",
    "b 1b",
    "__rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_end:",
    // x0 = param GPA: [0]=addr0, [8]=addr1. Signals 1 to MMIO_A (checkpoint), writes 0x55 and 0x66,
    // signals 2 to MMIO_A, then powers off.
    ".globl __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_end",
    "__rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "movz x3, #0x0900, lsl #16",
    "mov w4, #1",
    "strb w4, [x3]",
    "mov w5, #0x55",
    "strb w5, [x1]",
    "mov w6, #0x66",
    "strb w6, [x2]",
    "mov w4, #2",
    "strb w4, [x3]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_end:",
    // x0 = param GPA: [0]=vcpu1_mpidr, [8]=sec_entry, [16]=sec_param, [24]=start_gpa,
    // [32]=stride, [40]=count, [48]=ready_flag_gpa, [56]=mmio_addr.
    // Starts vCPU 1 via PSCI CPU_ON, waits for ready_flag, then loops dirtying count pages per pass.
    ".globl __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_end",
    "__rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_start:",
    "mov x19, x0",
    "ldr x1, [x19, #0]",
    "ldr x2, [x19, #8]",
    "ldr x3, [x19, #16]",
    "movz x0, #0x0003",
    "movk x0, #0xc400, lsl #16",
    "hvc #0",
    "cbz x0, 1f",
    "movz x4, #0x0100",
    "movk x4, #0x0900, lsl #16",
    "str x0, [x4]",
    "b .",
    "1:",
    "ldr x20, [x19, #48]",
    "2:",
    "ldarb w4, [x20]",
    "cbz w4, 2b",
    "ldr x21, [x19, #24]",
    "ldr x22, [x19, #32]",
    "ldr x23, [x19, #40]",
    "ldr x24, [x19, #56]",
    "mov w25, #0x30",
    "3:",
    "add w25, w25, #1",
    "mov x4, x21",
    "mov x5, x23",
    "4:",
    "strb w25, [x4]",
    "add x4, x4, x22",
    "subs x5, x5, #1",
    "b.ne 4b",
    "strb w25, [x24]",
    "b 3b",
    "__rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_end:",
    // x0 = param GPA: [0]=start_gpa, [8]=stride, [16]=count, [24]=ready_flag_gpa, [32]=mmio_addr.
    // Sets ready_flag = 1, then loops dirtying count pages per pass and signalling mmio_addr.
    ".globl __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_end",
    "__rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_start:",
    "mov x19, x0",
    "ldr x20, [x19, #24]",
    "mov w4, #1",
    "stlrb w4, [x20]",
    "ldr x21, [x19, #0]",
    "ldr x22, [x19, #8]",
    "ldr x23, [x19, #16]",
    "ldr x24, [x19, #32]",
    "mov w25, #0x70",
    "1:",
    "add w25, w25, #1",
    "mov x4, x21",
    "mov x5, x23",
    "2:",
    "strb w25, [x4]",
    "add x4, x4, x22",
    "subs x5, x5, #1",
    "b.ne 2b",
    "strb w25, [x24]",
    "b 1b",
    "__rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_end:",
    // x0 = param GPA: [0]=vcpu1_mpidr, [8]=sec_entry, [16]=sec_param, [24]=ram_gpa, [32]=mmio_addr.
    // Wakes redistributor 0, enables GICD, starts vCPU 1 via PSCI CPU_ON, writes 0x11 to ram_gpa
    // then mmio_addr, then powers off.
    ".globl __rvisor_kvm_machine_arm64_dirty_flush_save_boot_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_flush_save_boot_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_flush_save_boot_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_flush_save_boot_end",
    "__rvisor_kvm_machine_arm64_dirty_flush_save_boot_start:",
    "mov x19, x0",
    "movz x2, #0x080a, lsl #16",
    "ldr w4, [x2, #0x14]",
    "bic w4, w4, #2",
    "str w4, [x2, #0x14]",
    "1:",
    "ldr w4, [x2, #0x14]",
    "tbnz w4, #2, 1b",
    "movz x1, #0x0800, lsl #16",
    "mov w4, #0x12",
    "str w4, [x1, #0x000]",
    "dsb sy",
    "ldr x1, [x19, #0]",
    "ldr x2, [x19, #8]",
    "ldr x3, [x19, #16]",
    "movz x0, #0x0003",
    "movk x0, #0xc400, lsl #16",
    "hvc #0",
    "cbz x0, 2f",
    "movz x4, #0x0100",
    "movk x4, #0x0900, lsl #16",
    "str x0, [x4]",
    "b .",
    "2:",
    "ldr x4, [x19, #24]",
    "ldr x5, [x19, #32]",
    "mov w6, #0x11",
    "strb w6, [x4]",
    "strb w6, [x5]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_flush_save_boot_end:",
    // x0 = param GPA: [0]=ram_gpa, [8]=mmio_addr. Writes 0x22 to ram_gpa then mmio_addr, spins.
    ".globl __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_end",
    "__rvisor_kvm_machine_arm64_dirty_flush_save_secondary_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "mov w3, #0x22",
    "strb w3, [x1]",
    "strb w3, [x2]",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_flush_save_secondary_end:",
    // x0 = param GPA: [0]=ram_gpa_1, [8]=ram_gpa_2, [16]=mmio_addr.
    // Two consecutive (RAM store, MMIO store) instruction pairs, then PSCI SYSTEM_OFF.
    ".globl __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_end",
    "__rvisor_kvm_machine_arm64_dirty_ram_then_mmio_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "ldr x3, [x0, #16]",
    "mov w4, #0x11",
    "mov w5, #0x22",
    "strb w4, [x1]",
    "strb w4, [x3]",
    "strb w5, [x2]",
    "strb w5, [x3]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_ram_then_mmio_end:",
    // x0 = param GPA: [0]=mmio_addr, followed by rounds of [count, (target_gpa, byte_val) * count],
    // terminated by count == 0. After each round, writes the 1-based round number to mmio_addr;
    // after the terminator, powers off via PSCI SYSTEM_OFF.
    ".globl __rvisor_kvm_machine_arm64_dirty_write_rounds_start",
    ".hidden __rvisor_kvm_machine_arm64_dirty_write_rounds_start",
    ".globl __rvisor_kvm_machine_arm64_dirty_write_rounds_end",
    ".hidden __rvisor_kvm_machine_arm64_dirty_write_rounds_end",
    "__rvisor_kvm_machine_arm64_dirty_write_rounds_start:",
    "ldr x2, [x0, #0]",
    "add x3, x0, #8",
    "mov w6, #0",
    "1:",
    "ldr x1, [x3], #8",
    "cbz x1, 3f",
    "2:",
    "ldr x4, [x3, #0]",
    "ldr w5, [x3, #8]",
    "strb w5, [x4]",
    "add x3, x3, #16",
    "subs x1, x1, #1",
    "b.ne 2b",
    "add w6, w6, #1",
    "strb w6, [x2]",
    "b 1b",
    "3:",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_dirty_write_rounds_end:",
    // x0 = param GPA: [0]=p4_gpa, [8]=p5_gpa, [16]=p6_gpa, [24]=p7_gpa, [32]=mmio_a, [40]=mmio_b.
    // Reads byte from p4 -> [mmio_a]; writes 0xaa to p5; reads byte from p6 -> [mmio_a + 1];
    // writes 0xbb to p7; writes 1 to [mmio_b]; powers off via PSCI SYSTEM_OFF.
    ".globl __rvisor_kvm_machine_arm64_missing_rw_start",
    ".hidden __rvisor_kvm_machine_arm64_missing_rw_start",
    ".globl __rvisor_kvm_machine_arm64_missing_rw_end",
    ".hidden __rvisor_kvm_machine_arm64_missing_rw_end",
    "__rvisor_kvm_machine_arm64_missing_rw_start:",
    "ldr x1, [x0, #0]",
    "ldr x2, [x0, #8]",
    "ldr x3, [x0, #16]",
    "ldr x4, [x0, #24]",
    "ldr x5, [x0, #32]",
    "ldr x6, [x0, #40]",
    "ldrb w7, [x1]",
    "strb w7, [x5]",
    "mov w8, #0xaa",
    "strb w8, [x2]",
    "ldrb w7, [x3]",
    "strb w7, [x5, #1]",
    "mov w8, #0xbb",
    "strb w8, [x4]",
    "mov w8, #1",
    "strb w8, [x6]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_missing_rw_end:",
    // x0 = param GPA: [0]=vcpu1_mpidr, [8]=sec_entry, [16]=sec_param, [24]=ready_flag_gpa,
    // [32]=go_flag_gpa, [40]=target_gpa, [48]=mmio_addr.
    // Starts vCPU 1 via PSCI CPU_ON, waits for ready_flag, sets go_flag, reads [target_gpa],
    // reports that byte to mmio_addr, and spins.
    ".globl __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_start",
    ".hidden __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_start",
    ".globl __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_end",
    ".hidden __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_end",
    "__rvisor_kvm_machine_arm64_missing_two_vcpu_boot_start:",
    "mov x19, x0",
    "ldr x1, [x19, #0]",
    "ldr x2, [x19, #8]",
    "ldr x3, [x19, #16]",
    "movz x0, #0x0003",
    "movk x0, #0xc400, lsl #16",
    "hvc #0",
    "cbz x0, 1f",
    "movz x4, #0x0100",
    "movk x4, #0x0900, lsl #16",
    "str x0, [x4]",
    "b .",
    "1:",
    "ldr x20, [x19, #24]",
    "2:",
    "ldarb w4, [x20]",
    "cbz w4, 2b",
    "ldr x21, [x19, #32]",
    "mov w4, #1",
    "stlrb w4, [x21]",
    "ldr x22, [x19, #40]",
    "ldr x23, [x19, #48]",
    "ldrb w5, [x22]",
    "strb w5, [x23]",
    "b .",
    "__rvisor_kvm_machine_arm64_missing_two_vcpu_boot_end:",
    // x0 = param GPA: [0]=ready_flag_gpa, [8]=go_flag_gpa, [16]=target_gpa, [24]=mmio_addr.
    // Sets ready_flag = 1, waits for go_flag, reads [target_gpa], reports that byte to mmio_addr,
    // and spins.
    ".globl __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_start",
    ".hidden __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_start",
    ".globl __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_end",
    ".hidden __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_end",
    "__rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_start:",
    "mov x19, x0",
    "ldr x20, [x19, #0]",
    "mov w4, #1",
    "stlrb w4, [x20]",
    "ldr x21, [x19, #8]",
    "1:",
    "ldarb w4, [x21]",
    "cbz w4, 1b",
    "ldr x22, [x19, #16]",
    "ldr x23, [x19, #24]",
    "ldrb w5, [x22]",
    "strb w5, [x23]",
    "b .",
    "__rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_end:",
    // x0 = target GPA. Reads byte [x0], reports it to MMIO_A (must not be reached on fault),
    // then powers off via PSCI SYSTEM_OFF.
    ".globl __rvisor_kvm_machine_arm64_missing_read_one_start",
    ".hidden __rvisor_kvm_machine_arm64_missing_read_one_start",
    ".globl __rvisor_kvm_machine_arm64_missing_read_one_end",
    ".hidden __rvisor_kvm_machine_arm64_missing_read_one_end",
    "__rvisor_kvm_machine_arm64_missing_read_one_start:",
    "ldrb w1, [x0]",
    "movz x2, #0x0900, lsl #16",
    "strb w1, [x2]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_machine_arm64_missing_read_one_end:",
    ".popsection",
);

unsafe extern "C" {
    static __rvisor_kvm_machine_arm64_mmio_write_start: u8;
    static __rvisor_kvm_machine_arm64_mmio_write_end: u8;
    static __rvisor_kvm_machine_arm64_mmio_read_start: u8;
    static __rvisor_kvm_machine_arm64_mmio_read_end: u8;
    static __rvisor_kvm_machine_arm64_psci_shutdown_start: u8;
    static __rvisor_kvm_machine_arm64_psci_shutdown_end: u8;
    static __rvisor_kvm_machine_arm64_spin_start: u8;
    static __rvisor_kvm_machine_arm64_spin_end: u8;
    static __rvisor_kvm_machine_arm64_cpu_on_boot_start: u8;
    static __rvisor_kvm_machine_arm64_cpu_on_boot_end: u8;
    static __rvisor_kvm_machine_arm64_cpu_on_secondary_start: u8;
    static __rvisor_kvm_machine_arm64_cpu_on_secondary_end: u8;
    static __rvisor_kvm_machine_arm64_irqfd_main_start: u8;
    static __rvisor_kvm_machine_arm64_irqfd_main_end: u8;
    static __rvisor_kvm_machine_arm64_irqfd_irq_handler_start: u8;
    static __rvisor_kvm_machine_arm64_irqfd_irq_handler_end: u8;
    static __rvisor_kvm_machine_arm64_irqfd_sync_handler_start: u8;
    static __rvisor_kvm_machine_arm64_irqfd_sync_handler_end: u8;
    static __rvisor_kvm_machine_arm64_ioeventfd_start: u8;
    static __rvisor_kvm_machine_arm64_ioeventfd_end: u8;
    static __rvisor_kvm_machine_arm64_gprs_sysreg_start: u8;
    static __rvisor_kvm_machine_arm64_gprs_sysreg_end: u8;
    static __rvisor_kvm_machine_arm64_two_stores_start: u8;
    static __rvisor_kvm_machine_arm64_two_stores_end: u8;
    static __rvisor_kvm_machine_arm64_counter_start: u8;
    static __rvisor_kvm_machine_arm64_counter_end: u8;
    static __rvisor_kvm_machine_arm64_vtimer_armed_start: u8;
    static __rvisor_kvm_machine_arm64_vtimer_armed_end: u8;
    static __rvisor_kvm_machine_arm64_vtimer_asserted_start: u8;
    static __rvisor_kvm_machine_arm64_vtimer_asserted_end: u8;
    static __rvisor_kvm_machine_arm64_spi_pending_start: u8;
    static __rvisor_kvm_machine_arm64_spi_pending_end: u8;
    static __rvisor_kvm_machine_arm64_nisv_ldp_start: u8;
    static __rvisor_kvm_machine_arm64_nisv_ldp_end: u8;
    static __rvisor_kvm_machine_arm64_nisv_sync_handler_start: u8;
    static __rvisor_kvm_machine_arm64_nisv_sync_handler_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_write_list_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_write_list_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_stride_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_stride_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_spin_writer_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_spin_writer_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_ro_read_write_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_ro_read_write_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_flush_save_boot_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_flush_save_boot_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_end: u8;
    static __rvisor_kvm_machine_arm64_dirty_write_rounds_start: u8;
    static __rvisor_kvm_machine_arm64_dirty_write_rounds_end: u8;
    static __rvisor_kvm_machine_arm64_missing_rw_start: u8;
    static __rvisor_kvm_machine_arm64_missing_rw_end: u8;
    static __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_start: u8;
    static __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_end: u8;
    static __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_start: u8;
    static __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_end: u8;
    static __rvisor_kvm_machine_arm64_missing_read_one_start: u8;
    static __rvisor_kvm_machine_arm64_missing_read_one_end: u8;
}

fn asm_bytes(start: *const u8, end: *const u8) -> &'static [u8] {
    let len = (end as usize)
        .checked_sub(start as usize)
        .expect("guest asm labels out of order");
    assert!(len > 0 && len.is_multiple_of(4));
    // SAFETY: `start..end` spans static immutable code bytes emitted by `global_asm!`.
    unsafe { core::slice::from_raw_parts(start, len) }
}

fn try_kvm() -> Option<Kvm> {
    match Kvm::open() {
        Ok(kvm) => Some(kvm),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    }
}

struct KickOnDrop {
    kicker: Kicker,
    armed: bool,
}

impl KickOnDrop {
    fn new(kicker: Kicker) -> Self {
        Self {
            kicker,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for KickOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.kicker.kick();
        }
    }
}

fn dirty_page_size() -> usize {
    let bytes = dirty_page_bytes();
    assert!(
        bytes >= 4096 && bytes.is_power_of_two(),
        "unexpected dirty_page_bytes: {bytes}"
    );
    usize::try_from(bytes).expect("dirty_page_bytes fits usize")
}

fn write_u64s(ram: &GuestRam, offset: u64, values: &[u64]) {
    let mut buf = Vec::with_capacity(values.len() * 8);
    for &v in values {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    ram.write(offset, &buf).expect("ram.write u64s");
}

fn copy_ram_bytes(ram: &GuestRam) -> Vec<u8> {
    let mut buf = vec![0u8; usize::try_from(ram.len()).expect("ram.len fits usize")];
    ram.read(0, &mut buf).expect("ram.read all");
    buf
}

fn assert_dirty_set(reported: &[DirtyPage], expected: &BTreeSet<DirtyPage>) {
    assert!(
        reported.windows(2).all(|w| w[0] < w[1]),
        "dirty pages must be strictly sorted and deduplicated: {reported:?}"
    );
    let reported_set: BTreeSet<DirtyPage> = reported.iter().copied().collect();
    let missing: Vec<DirtyPage> = expected.difference(&reported_set).copied().collect();
    let unexpected: Vec<DirtyPage> = reported_set.difference(expected).copied().collect();
    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "dirty page mismatch: missing ({}) {:?}, unexpected ({}) {:?}",
        missing.len(),
        &missing[..missing.len().min(16)],
        unexpected.len(),
        &unexpected[..unexpected.len().min(16)],
    );
}

fn try_build_machine(kvm: &Kvm, vcpu_count: usize) -> Option<Machine<Arm64>> {
    let vcpus = vec![Arm64VcpuConfig; vcpu_count];
    let machine = match Arm64::build(kvm, &DEFAULT_VM_CFG, &vcpus) {
        Ok(machine) => machine,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: Arm64::build unsupported on this host");
            return None;
        }
        Err(e) => panic!("unexpected Arm64::build() error: {e:?}"),
    };
    assert_eq!(machine.vcpus.len(), vcpu_count);
    for (idx, vcpu) in machine.vcpus.iter().enumerate() {
        assert_eq!(vcpu.index() as usize, idx);
    }
    assert_eq!(machine.config, (DEFAULT_VM_CFG, vcpus));
    Some(machine)
}

fn try_build_with_ram_bytes(
    kvm: &Kvm,
    vcpu_count: usize,
    ram_bytes: usize,
) -> Option<(
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<Arm64>,
)> {
    let machine = try_build_machine(kvm, vcpu_count)?;
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    machine
        .vm
        .set_ram(0, RAM_GPA, &ram, false)
        .expect("vm.set_ram");
    Some((host, region, ram, machine))
}

fn try_build_with_ram(
    kvm: &Kvm,
    vcpu_count: usize,
) -> Option<(
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<Arm64>,
)> {
    try_build_with_ram_bytes(kvm, vcpu_count, RAM_LEN)
}

fn run_bounded(limit: Duration, body: impl FnOnce(&dyn Fn(String)) + Send + 'static) {
    let step = Arc::new(Mutex::new(String::from("start")));
    let (tx, rx) = mpsc::channel();
    let worker = {
        let step = Arc::clone(&step);
        std::thread::spawn(move || {
            body(&|s| *step.lock().unwrap() = s);
            let _ = tx.send(());
        })
    };
    match rx.recv_timeout(limit) {
        Ok(()) => worker.join().expect("worker thread panicked"),
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("body dropped its sender"))
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!(
                "not finished after {limit:?}; last step: {}",
                step.lock().unwrap()
            )
        }
    }
}

#[test]
fn machine_arm64_mmio_write_exits_with_addr_width_and_data() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_mmio_write_start,
            &raw const __rvisor_kvm_machine_arm64_mmio_write_end,
        );
        ram.write(0, code).expect("ram.write");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        note("run 1-byte write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [0x42, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("run 4-byte write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Mmio {
                addr: MMIO_A + 4,
                len: 4,
                write: true,
                data: [0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0],
            }
        );

        note("run 8-byte write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 3"),
            VmExit::Mmio {
                addr: MMIO_A + 8,
                len: 8,
                write: true,
                data: [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01],
            }
        );

        note("run shutdown".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 4"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_mmio_read_requires_complete_read_and_returns_value() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_mmio_read_start,
            &raw const __rvisor_kvm_machine_arm64_mmio_read_end,
        );
        ram.write(0, code).expect("ram.write");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        note("run mmio read".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: false,
                data: [0; 8],
            }
        );

        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
        assert_eq!(
            machine.vcpus[0].complete_read(&[0xef, 0xbe]),
            Err(PlatformError::InvalidArgument)
        );
        machine.vcpus[0]
            .complete_read(&0xdead_beefu32.to_le_bytes())
            .expect("complete_read");
        assert_eq!(
            machine.vcpus[0].complete_read(&0xdead_beefu32.to_le_bytes()),
            Err(PlatformError::InvalidArgument)
        );

        // Next `run` completes the read (register write-back + PC advance) and hits the write-back store.
        note("run mmio write-back".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0xef, 0xbe, 0xad, 0xde, 0, 0, 0, 0],
            }
        );

        note("run shutdown".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 3"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_psci_system_off_exits_as_shutdown() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_psci_shutdown_start,
            &raw const __rvisor_kvm_machine_arm64_psci_shutdown_end,
        );
        ram.write(0, code).expect("ram.write");
        Arm64::set_boot_state(&machine, &Arm64BootState { pc: RAM_GPA, x0: 0 })
            .expect("set_boot_state");

        note("run shutdown".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_kick_before_run_and_while_spinning() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let flag_off: u64 = 0x2000;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_spin_start,
            &raw const __rvisor_kvm_machine_arm64_spin_end,
        );
        ram.write(0, code).expect("ram.write");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + flag_off,
            },
        )
        .expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();

        note("kick before run".into());
        kicker.kick();
        assert_eq!(machine.vcpus[0].run().expect("run 1"), VmExit::Interrupted);
        let mut entered = [0u8; 1];
        ram.read(flag_off, &mut entered).expect("ram.read flag");
        assert_eq!(
            entered[0], 0,
            "pre-kicked run must return Interrupted without entering the guest"
        );
        assert!(!machine.vcpus[0].has_run());

        note("kick from another thread while spinning".into());
        let exit = std::thread::scope(|s| {
            let kicker_thread = s.spawn(|| {
                let mut flag = [0u8; 1];
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    ram.read(flag_off, &mut flag).expect("ram.read flag");
                    if flag[0] == 1 && machine.vcpus[0].is_running() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let mpidr = Arm64::mpidr(&machine.vcpus[0]);
                let boot = Arm64::set_boot_state(&machine, &Arm64BootState::default());
                kicker.kick();
                assert_eq!(flag[0], 1, "guest did not enter spin loop");
                assert_eq!(
                    mpidr.err(),
                    Some(PlatformError::InvalidArgument),
                    "mpidr must refuse a vCPU inside run"
                );
                assert_eq!(
                    boot.err(),
                    Some(PlatformError::InvalidArgument),
                    "set_boot_state must refuse while a vCPU is inside run"
                );
            });
            let res = machine.vcpus[0].run().expect("run 2");
            kicker_thread.join().expect("kicker thread panicked");
            res
        });
        assert_eq!(exit, VmExit::Interrupted);
        assert!(machine.vcpus[0].has_run());

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_psci_cpu_on_starts_powered_off_secondary_vcpu() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 2) else {
            return;
        };
        let vcpu1_mpidr = Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)");
        let vcpu0_mpidr = Arm64::mpidr(&machine.vcpus[0]).expect("mpidr(vcpu0)");
        assert_ne!(vcpu0_mpidr, vcpu1_mpidr);

        let secondary_off: u64 = 0x1000;
        let param_off: u64 = 0x2000;
        let context_id: u64 = 0x1122_3344_5566_7788;

        let boot_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_cpu_on_boot_start,
            &raw const __rvisor_kvm_machine_arm64_cpu_on_boot_end,
        );
        let secondary_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_cpu_on_secondary_start,
            &raw const __rvisor_kvm_machine_arm64_cpu_on_secondary_end,
        );
        ram.write(0, boot_code).expect("ram.write boot");
        ram.write(secondary_off, secondary_code)
            .expect("ram.write secondary");

        let mut params = [0u8; 32];
        params[0..8].copy_from_slice(&vcpu1_mpidr.to_le_bytes());
        params[8..16].copy_from_slice(&(RAM_GPA + secondary_off).to_le_bytes());
        params[16..24].copy_from_slice(&context_id.to_le_bytes());
        params[24..32].copy_from_slice(&MMIO_B.to_le_bytes());
        ram.write(param_off, &params).expect("ram.write params");

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        let kicker1 = machine.vcpus[1].kicker();

        note("kick powered-off vcpu 1".into());
        let powered_off_exit = std::thread::scope(|s| {
            let vcpu1 = s.spawn(|| machine.vcpus[1].run());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !machine.vcpus[1].is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                machine.vcpus[1].is_running(),
                "vCPU 1 did not enter KVM_RUN"
            );
            std::thread::sleep(Duration::from_millis(20));
            kicker1.kick();
            vcpu1.join().expect("vcpu 1 thread panicked")
        });
        assert_eq!(powered_off_exit, Ok(VmExit::Interrupted));

        note("power on vcpu 1 via PSCI CPU_ON".into());
        let (vcpu0_exit, vcpu1_exit) = std::thread::scope(|s| {
            let vcpu1 = s.spawn(|| machine.vcpus[1].run());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !machine.vcpus[1].is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                machine.vcpus[1].is_running(),
                "vCPU 1 did not re-enter KVM_RUN"
            );
            let exit0 = machine.vcpus[0].run();
            let cpu_on_ok = VmExit::Mmio {
                addr: MMIO_B,
                len: 8,
                write: true,
                data: [0; 8],
            };
            if exit0 != Ok(cpu_on_ok) {
                kicker1.kick();
            }
            let exit1 = vcpu1.join().expect("vcpu 1 thread panicked");
            (exit0, exit1)
        });

        assert_eq!(
            vcpu0_exit.expect("vcpu 0 run"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 8,
                write: true,
                data: [0; 8],
            }
        );
        assert_eq!(
            vcpu1_exit.expect("vcpu 1 run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 8,
                write: true,
                data: context_id.to_le_bytes(),
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_irqfd_delivers_spi_through_vgicv3() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let line = Arm64::irq_line(&machine.irqchip, 0).expect("irq_line(0)");
        assert_eq!(line, 0);
        assert_eq!(Arm64::irq_line(&machine.irqchip, 95), Some(95));
        assert_eq!(Arm64::irq_line(&machine.irqchip, 96), None);

        let trigger = new_eventfd(false);
        machine.vm.irqfd(line, trigger.as_fd()).expect("vm.irqfd");

        let vbar_off: u64 = 0x2000;
        let main_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_irqfd_main_start,
            &raw const __rvisor_kvm_machine_arm64_irqfd_main_end,
        );
        let irq_handler = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_irqfd_irq_handler_start,
            &raw const __rvisor_kvm_machine_arm64_irqfd_irq_handler_end,
        );
        let sync_handler = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_irqfd_sync_handler_start,
            &raw const __rvisor_kvm_machine_arm64_irqfd_sync_handler_end,
        );
        assert!(irq_handler.len() <= 0x80);
        assert!(sync_handler.len() <= 0x80);

        ram.write(0, main_code).expect("ram.write main");
        ram.write(vbar_off + 0x200, sync_handler)
            .expect("ram.write sync handler");
        ram.write(vbar_off + 0x280, irq_handler)
            .expect("ram.write irq handler");

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("run until guest ready".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run ready"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("trigger irqfd and run handler".into());
        let mut trigger_file = File::from(trigger);
        trigger_file
            .write_all(&1u64.to_ne_bytes())
            .expect("write irqfd");

        let irq_exit = machine.vcpus[0].run().expect("run irq handler");
        match irq_exit {
            VmExit::Mmio {
                addr,
                len: 4,
                write: true,
                data,
            } => {
                assert_eq!(addr, MMIO_A);
                let intid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                assert_eq!(intid, 32 + line);
            }
            other => panic!("expected MMIO INTID report, got {other:?}"),
        }

        note("run eoi and shutdown".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(trigger_file);
        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_ioeventfd_absorbs_matching_writes_without_exit() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let notify = new_eventfd(true);
        machine
            .vm
            .ioeventfd(MMIO_A, 4, notify.as_fd())
            .expect("vm.ioeventfd");

        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_ioeventfd_start,
            &raw const __rvisor_kvm_machine_arm64_ioeventfd_end,
        );
        ram.write(0, code).expect("ram.write");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        note("run past ioeventfd to second mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0x55, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut file = File::from(notify);
        let mut count_bytes = [0u8; 8];
        file.read_exact(&mut count_bytes)
            .expect("read ioeventfd counter");
        assert_eq!(u64::from_ne_bytes(count_bytes), 1);

        note("run shutdown".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(file);
        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_build_rejects_invalid_config_and_excess_ipa() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let one_vcpu = [Arm64VcpuConfig];

    // Confirm the host supports the baseline configuration before testing validation rejections.
    match Arm64::build(&kvm, &DEFAULT_VM_CFG, &one_vcpu) {
        Ok(_machine) => {}
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: Arm64::build unsupported on this host");
            return;
        }
        Err(e) => panic!("unexpected Arm64::build() error: {e:?}"),
    }

    // No vCPUs.
    assert_eq!(
        Arm64::build(&kvm, &DEFAULT_VM_CFG, &[]).err(),
        Some(PlatformError::InvalidArgument)
    );

    // More vCPUs than KVM_CAP_MAX_VCPUS.
    assert_eq!(
        Arm64::build(&kvm, &DEFAULT_VM_CFG, &vec![Arm64VcpuConfig; 1 << 20]).err(),
        Some(PlatformError::InvalidArgument)
    );

    // IPA below 32 bits.
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                ipa_bits: 31,
                ..DEFAULT_VM_CFG
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );

    // IPA above host KVM_CAP_ARM_VM_IPA_SIZE.
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                ipa_bits: 60,
                ..DEFAULT_VM_CFG
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::Unsupported)
    );

    // GIC distributor ending above 1 << ipa_bits.
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                ipa_bits: IPA_BITS,
                gic_dist_addr: 1u64 << IPA_BITS,
                gic_redist_addr: GIC_REDIST_GPA,
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );

    // GIC redistributor starting 64 KiB below the IPA limit (needs 128 KiB per vCPU).
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                ipa_bits: IPA_BITS,
                gic_dist_addr: GIC_DIST_GPA,
                gic_redist_addr: (1u64 << IPA_BITS) - 0x1_0000,
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );

    // Unaligned GIC addresses.
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                gic_dist_addr: GIC_DIST_GPA + 0x1000,
                ..DEFAULT_VM_CFG
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                gic_redist_addr: GIC_REDIST_GPA + 0x1000,
                ..DEFAULT_VM_CFG
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );

    // Distributor inside the redistributor region.
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                gic_dist_addr: GIC_REDIST_GPA + 0x1_0000,
                ..DEFAULT_VM_CFG
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );

    // Overlapping distributor and redistributor regions.
    assert_eq!(
        Arm64::build(
            &kvm,
            &Arm64VmConfig {
                gic_dist_addr: GIC_DIST_GPA,
                gic_redist_addr: GIC_DIST_GPA,
                ..DEFAULT_VM_CFG
            },
            &one_vcpu,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );
}

#[test]
fn machine_arm64_set_boot_state_fails_after_vcpu_has_run() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 2) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_psci_shutdown_start,
            &raw const __rvisor_kvm_machine_arm64_psci_shutdown_end,
        );
        ram.write(0, code).expect("ram.write");
        let boot = Arm64BootState { pc: RAM_GPA, x0: 0 };
        Arm64::set_boot_state(&machine, &boot).expect("initial set_boot_state");

        note("run vcpu 0".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );
        assert!(machine.vcpus[0].has_run());
        assert!(!machine.vcpus[1].has_run());

        assert_eq!(
            Arm64::set_boot_state(&machine, &boot),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_vm_set_ram_rejects_unaligned_ranges() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(RAM_LEN).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    let machine = match Arm64::build(&kvm, &DEFAULT_VM_CFG, &[Arm64VcpuConfig]) {
        Ok(machine) => machine,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: Arm64::build unsupported on this host");
            drop(ram);
            host.release_region(region.id).expect("release_region");
            return;
        }
        Err(e) => panic!("unexpected Arm64::build() error: {e:?}"),
    };

    assert_eq!(
        machine.vm.set_ram(0, RAM_GPA + 1, &ram, false),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        machine.vm.set_ram(0, RAM_GPA + 0x800, &ram, false),
        Err(PlatformError::InvalidArgument)
    );

    drop(machine);
    drop(ram);
    host.release_region(region.id).expect("release_region");
}

fn build_from_encoded_config(kvm: &Kvm, cfg_bytes: &[u8], ram: &GuestRam) -> Machine<Arm64> {
    let (vm_cfg, vcpu_cfgs) = Arm64::decode_config(cfg_bytes).expect("decode_config");
    let machine = Arm64::build(kvm, &vm_cfg, &vcpu_cfgs).expect("Arm64::build");
    machine
        .vm
        .set_ram(0, RAM_GPA, ram, false)
        .expect("vm.set_ram");
    machine
}

fn split_state_sections(blob: &[u8]) -> Vec<(usize, &[u8])> {
    assert!(blob.len() >= 8);
    assert_eq!(&blob[0..8], b"RVVA0001");
    let mut pos = 8usize;
    let mut out = Vec::new();
    while pos < blob.len() {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().unwrap()) as usize;
        let payload_start = pos + 4;
        let payload_end = payload_start + len;
        out.push((pos, &blob[payload_start..payload_end]));
        pos = payload_end;
    }
    assert_eq!(pos, blob.len());
    out
}

fn install_irq_vectors(ram: &GuestRam, vbar_off: u64) {
    let irq_handler = asm_bytes(
        &raw const __rvisor_kvm_machine_arm64_irqfd_irq_handler_start,
        &raw const __rvisor_kvm_machine_arm64_irqfd_irq_handler_end,
    );
    let sync_handler = asm_bytes(
        &raw const __rvisor_kvm_machine_arm64_irqfd_sync_handler_start,
        &raw const __rvisor_kvm_machine_arm64_irqfd_sync_handler_end,
    );
    assert!(irq_handler.len() <= 0x80);
    assert!(sync_handler.len() <= 0x80);
    ram.write(vbar_off + 0x200, sync_handler)
        .expect("ram.write sync handler");
    ram.write(vbar_off + 0x280, irq_handler)
        .expect("ram.write irq handler");
}

fn save_machine(machine: &Machine<Arm64>) -> (Vec<u8>, Vec<u8>) {
    Arm64::flush_to_guest_ram(machine).expect("flush_to_guest_ram");
    let mut cfg_bytes = Vec::new();
    Arm64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
    let mut state = Vec::new();
    Arm64::save(machine, &mut state).expect("save");
    (cfg_bytes, state)
}

#[test]
fn machine_arm64_prepare_restore_checks_machine_view() {
    use rvisor_kernel_platform::kvm::machine::{MachineMismatch, MachineRestoreError};

    let Some(kvm) = try_kvm() else {
        return;
    };
    let Some(src) = try_build_machine(&kvm, 2) else {
        return;
    };
    let dest = Arm64::build(&kvm, &src.config.0, &src.config.1).expect("build destination");
    let view = Arm64::machine_view(&src);
    assert!(!view.is_empty());
    assert_eq!(Arm64::machine_view(&dest), view);
    let (_, state) = save_machine(&src);
    assert_eq!(Arm64::prepare_restore(&dest, view, &state), Ok(()));
    let mut wrong_regs = state.clone();
    let secondary_regs = split_state_sections(&state)[6].0;
    wrong_regs[secondary_regs + 8] ^= 1; // first id after the section length and register count
    assert_eq!(
        Arm64::prepare_restore(&dest, view, &wrong_regs),
        Err(MachineRestoreError::Platform(
            PlatformError::InvalidArgument
        ))
    );

    let word = |off: usize| u32::from_le_bytes(view[off..off + 4].try_into().unwrap());
    let doubleword = |off: usize| u64::from_le_bytes(view[off..off + 8].try_into().unwrap());
    let id_count = word(32) as usize;
    let count_offset = 36 + id_count * 8;
    let pair_count = word(count_offset) as usize;
    let pairs = count_offset + 4;
    let gic = pairs + pair_count * 16;
    let kind_count = word(gic + 12) as usize;
    assert_eq!(gic + 16 + kind_count * 16, view.len());
    if let Ok(midr) =
        std::fs::read_to_string("/sys/devices/system/cpu/cpu0/regs/identification/midr_el1")
    {
        let midr = u64::from_str_radix(midr.trim().trim_start_matches("0x"), 16).unwrap();
        assert!((0..kind_count).any(|kind| doubleword(gic + 16 + kind * 16) == midr));
    }
    let value_offset = |id| {
        (pairs..pairs + pair_count * 16)
            .step_by(16)
            .find(|&off| doubleword(off) == id)
            .expect("missing identification register")
            + 8
    };
    const MIDR_EL1: u64 = 0x6030_0000_0013_c000;
    const CNTFRQ_EL0: u64 = 0x6030_0000_0013_df00;
    const DCZID_EL0: u64 = 0x6030_0000_0013_d807;
    let cntfrq = doubleword(value_offset(CNTFRQ_EL0));
    let dczid = doubleword(value_offset(DCZID_EL0));
    // FNV-1a, to compare the views of two hosts by eye.
    let fingerprint = view.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    eprintln!(
        "machine view: {} bytes, fingerprint {fingerprint:016x}, {id_count} register ids, {pair_count} identification pairs, MIDR_EL1={:#x}, CNTFRQ_EL0={cntfrq} Hz, DCZID_EL0={dczid:#x}, GICD_TYPER={:#x}, GICD_IIDR={:#x}, GICD_TYPER2={:#x}, {kind_count} core kinds",
        view.len(),
        doubleword(value_offset(MIDR_EL1)),
        word(gic),
        word(gic + 4),
        word(gic + 8),
    );

    let off = value_offset(MIDR_EL1);
    let host = doubleword(off);
    let mut changed = view.to_vec();
    changed[off] ^= 1;
    assert_eq!(
        Arm64::prepare_restore(&dest, &changed, &state),
        Err(MachineRestoreError::Mismatch(MachineMismatch::Register {
            id: MIDR_EL1,
            saved: host ^ 1,
            host,
        }))
    );
    let mut changed = view.to_vec();
    changed[0] ^= 1;
    assert_eq!(
        Arm64::prepare_restore(&dest, &changed, &state),
        Err(MachineRestoreError::Mismatch(MachineMismatch::VcpuInit {
            word: 0,
            saved: word(0) ^ 1,
            host: word(0),
        }))
    );
    if kind_count > 0 {
        let mut changed = view.to_vec();
        changed[gic + 16] ^= 1;
        assert_eq!(
            Arm64::prepare_restore(&dest, &changed, &state),
            Err(MachineRestoreError::Mismatch(MachineMismatch::CoreKinds))
        );
    }
    assert_eq!(
        Arm64::prepare_restore(&dest, &view[..view.len() - 1], &state),
        Err(MachineRestoreError::Platform(
            PlatformError::InvalidArgument
        ))
    );
}

#[test]
fn machine_arm64_config_encoding_round_trips() {
    for (ipa_bits, dist, redist, count) in [
        (32u8, 0x0800_0000u64, 0x080a_0000u64, 1usize),
        (40, 0x0800_0000, 0x080a_0000, 2),
        (48, 0x1000_0000, 0x2000_0000, 8),
    ] {
        let vm_cfg = Arm64VmConfig {
            ipa_bits,
            gic_dist_addr: dist,
            gic_redist_addr: redist,
        };
        let vcpus = vec![Arm64VcpuConfig; count];
        let mut buf = Vec::new();
        Arm64::encode_config(&vm_cfg, &vcpus, &mut buf);
        assert_eq!(buf.len(), 29);
        let decoded = Arm64::decode_config(&buf).expect("decode_config");
        assert_eq!(decoded, (vm_cfg, vcpus));
    }

    // Appends to non-empty buffer without clobbering prefix.
    let mut prefixed = vec![0xde, 0xad];
    Arm64::encode_config(
        &DEFAULT_VM_CFG,
        &[Arm64VcpuConfig, Arm64VcpuConfig],
        &mut prefixed,
    );
    assert_eq!(&prefixed[..2], &[0xde, 0xad]);
    assert_eq!(
        Arm64::decode_config(&prefixed[2..]),
        Ok((DEFAULT_VM_CFG, vec![Arm64VcpuConfig; 2]))
    );

    let mut valid = Vec::new();
    Arm64::encode_config(&DEFAULT_VM_CFG, &[Arm64VcpuConfig], &mut valid);

    for count in [0u32, 513, u32::MAX] {
        let mut bad_count = valid.clone();
        bad_count[25..29].copy_from_slice(&count.to_le_bytes());
        assert_eq!(
            Arm64::decode_config(&bad_count),
            Err(PlatformError::InvalidArgument)
        );
    }

    for trunc in 0..valid.len() {
        assert_eq!(
            Arm64::decode_config(&valid[..trunc]),
            Err(PlatformError::InvalidArgument)
        );
    }

    let mut trailing = valid.clone();
    trailing.push(0);
    assert_eq!(
        Arm64::decode_config(&trailing),
        Err(PlatformError::InvalidArgument)
    );

    let mut wrong_magic = valid.clone();
    wrong_magic[..8].copy_from_slice(b"RVAC0002");
    assert_eq!(
        Arm64::decode_config(&wrong_magic),
        Err(PlatformError::InvalidArgument)
    );
    wrong_magic[..8].copy_from_slice(b"BADMAGIC");
    assert_eq!(
        Arm64::decode_config(&wrong_magic),
        Err(PlatformError::InvalidArgument)
    );

    for bad_ipa in [0u8, 16, 31] {
        let mut bad = valid.clone();
        bad[8] = bad_ipa;
        assert_eq!(
            Arm64::decode_config(&bad),
            Err(PlatformError::InvalidArgument)
        );
    }
}

#[test]
fn machine_arm64_save_restore_keeps_gprs_and_sysreg() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let param_off: u64 = 0x2000;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_gprs_sysreg_start,
            &raw const __rvisor_kvm_machine_arm64_gprs_sysreg_end,
        );
        ram.write(0, code).expect("ram.write code");

        let mut expected = [0u64; 29];
        for (i, slot) in expected.iter_mut().enumerate() {
            let n = (i + 1) as u64;
            *slot = 0x1000_2000_3000_4000u64.wrapping_add(n.wrapping_mul(0x0101_0101_0101_0101));
        }
        let mut table = Vec::with_capacity(29 * 8);
        for val in expected {
            table.extend_from_slice(&val.to_le_bytes());
        }
        ram.write(param_off, &table).expect("ram.write table");

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("run to checkpoint exit".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run checkpoint"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0; 8],
            }
        );

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore into new machine".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");

        note("verify reported x1..x28 and TPIDR_EL1".into());
        for (i, &want) in expected.iter().enumerate() {
            let exit = machine2.vcpus[0].run().expect("run report");
            assert_eq!(
                exit,
                VmExit::Mmio {
                    addr: MMIO_A + (i as u64) * 8,
                    len: 8,
                    write: true,
                    data: want.to_le_bytes(),
                },
                "mismatch at register slot {i}"
            );
        }
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_refuses_unsettled_vcpu_and_resumes_after_store() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_two_stores_start,
            &raw const __rvisor_kvm_machine_arm64_two_stores_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        note("run first mmio store".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("save refused before settle, truncating out to entry length".into());
        let mut sentinel = vec![0xaa, 0xbb, 0xcc];
        assert_eq!(
            Arm64::save(&machine, &mut sentinel),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(sentinel, vec![0xaa, 0xbb, 0xcc]);

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore and verify continuation after first store".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0x22, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_restore_after_settled_mmio_read() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_mmio_read_start,
            &raw const __rvisor_kvm_machine_arm64_mmio_read_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        note("run mmio read".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run read"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: false,
                data: [0; 8],
            }
        );
        assert_eq!(
            machine.vcpus[0].settle(),
            Err(PlatformError::InvalidArgument)
        );

        note("complete read, settle, save".into());
        machine.vcpus[0]
            .complete_read(&0xdead_beefu32.to_le_bytes())
            .expect("complete_read");
        let mut buf = Vec::new();
        assert_eq!(
            Arm64::save(&machine, &mut buf),
            Err(PlatformError::InvalidArgument)
        );
        assert!(buf.is_empty());

        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore and verify guest received read value".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run write-back"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0xef, 0xbe, 0xad, 0xde, 0, 0, 0, 0],
            }
        );
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_restore_continues_counter() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_counter_start,
            &raw const __rvisor_kvm_machine_arm64_counter_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        note("read CNTFRQ_EL0 and initial CNTVCT_EL0".into());
        let cntfrq = match machine.vcpus[0].run().expect("run cntfrq") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 8,
                write: true,
                data,
            } => u64::from_le_bytes(data),
            other => panic!("expected CNTFRQ_EL0 write, got {other:?}"),
        };
        assert!(cntfrq > 0, "CNTFRQ_EL0 must be non-zero");

        // Let the guest counter move well away from zero, so a counter that restarted would go back.
        std::thread::sleep(Duration::from_secs(2));
        let pause = Duration::from_secs(3);
        let started = Instant::now();
        let t_before = match machine.vcpus[0].run().expect("run cntvct before") {
            VmExit::Mmio {
                addr,
                len: 8,
                write: true,
                data,
            } if addr == MMIO_A + 8 => u64::from_le_bytes(data),
            other => panic!("expected CNTVCT_EL0 before write, got {other:?}"),
        };

        assert!(
            t_before >= cntfrq,
            "guest counter {t_before} is under one second ({cntfrq} Hz) after a 2 s wait"
        );

        note("settle, save, sleep 3 s".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        std::thread::sleep(pause);

        note("restore and read CNTVCT_EL0 after downtime".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");
        let t_after = match machine2.vcpus[0].run().expect("run cntvct after") {
            VmExit::Mmio {
                addr: MMIO_B,
                len: 8,
                write: true,
                data,
            } => u64::from_le_bytes(data),
            other => panic!("expected CNTVCT_EL0 after write, got {other:?}"),
        };
        let awake = started.elapsed().saturating_sub(pause);
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        assert!(
            t_after >= t_before,
            "counter went backwards: before={t_before}, after={t_after}"
        );
        let delta = u128::from(t_after - t_before);
        let awake_ticks = awake.as_nanos() * u128::from(cntfrq) / 1_000_000_000;
        let max_delta = awake_ticks + u128::from(cntfrq / 2);
        assert!(
            delta < max_delta,
            "counter advanced by {delta} ticks; the machine existed for {awake_ticks} ticks outside the {pause:?} pause ({cntfrq} Hz)"
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_restore_armed_virtual_timer_fires() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let vbar_off: u64 = 0x2000;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_vtimer_armed_start,
            &raw const __rvisor_kvm_machine_arm64_vtimer_armed_end,
        );
        ram.write(0, code).expect("ram.write main");
        install_irq_vectors(&ram, vbar_off);

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("run until timer armed and checkpoint exit".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run ready"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore and wait for virtual timer IRQ 27".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");

        match machine2.vcpus[0].run().expect("run timer irq") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data,
            } => {
                let intid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                assert_eq!(intid, 27);
            }
            other => panic!("expected INTID 27 MMIO report, got {other:?}"),
        }
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_restore_asserted_virtual_timer_fires() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let vbar_off: u64 = 0x2000;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_vtimer_asserted_start,
            &raw const __rvisor_kvm_machine_arm64_vtimer_asserted_end,
        );
        ram.write(0, code).expect("ram.write main");
        install_irq_vectors(&ram, vbar_off);

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("run until timer asserted with IRQs masked".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run ready"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore, unmask, and expect INTID 27".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");

        match machine2.vcpus[0].run().expect("run timer irq") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data,
            } => {
                let intid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                assert_eq!(intid, 27);
            }
            other => panic!("expected INTID 27 MMIO report, got {other:?}"),
        }
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_restore_pending_edge_spi_survives() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let line = Arm64::irq_line(&machine.irqchip, 0).expect("irq_line(0)");
        let trigger = new_eventfd(false);
        machine.vm.irqfd(line, trigger.as_fd()).expect("vm.irqfd");

        let vbar_off: u64 = 0x2000;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_spi_pending_start,
            &raw const __rvisor_kvm_machine_arm64_spi_pending_end,
        );
        ram.write(0, code).expect("ram.write main");
        install_irq_vectors(&ram, vbar_off);

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("run until SPI 0 configured with IRQs masked".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run configured"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("pulse irqfd while IRQs masked, then run to second exit".into());
        let mut trigger_file = File::from(trigger);
        trigger_file
            .write_all(&1u64.to_ne_bytes())
            .expect("write irqfd");

        assert_eq!(
            machine.vcpus[0].run().expect("run after pulse"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [2, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(trigger_file);
        drop(machine);

        note("restore and verify pending SPI 0 delivers INTID 32".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");

        match machine2.vcpus[0].run().expect("run spi irq") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data,
            } => {
                let intid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                assert_eq!(intid, 32 + line);
            }
            other => panic!("expected INTID 32 MMIO report, got {other:?}"),
        }
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_restore_secondary_vcpu_power_states() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("part 1: powered-off secondary stays powered off".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 2) else {
            return;
        };
        let vcpu1_mpidr = Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)");
        let secondary_off: u64 = 0x1000;
        let param_off: u64 = 0x2000;
        let context_id: u64 = 0x1122_3344_5566_7788;
        let cpu_on_ok = VmExit::Mmio {
            addr: MMIO_B,
            len: 8,
            write: true,
            data: [0; 8],
        };
        let boot = Arm64BootState {
            pc: RAM_GPA,
            x0: RAM_GPA + param_off,
        };

        let boot_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_cpu_on_boot_start,
            &raw const __rvisor_kvm_machine_arm64_cpu_on_boot_end,
        );
        let secondary_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_cpu_on_secondary_start,
            &raw const __rvisor_kvm_machine_arm64_cpu_on_secondary_end,
        );
        ram.write(0, boot_code).expect("ram.write boot");
        ram.write(secondary_off, secondary_code)
            .expect("ram.write secondary");

        let mut params = [0u8; 32];
        params[0..8].copy_from_slice(&vcpu1_mpidr.to_le_bytes());
        params[8..16].copy_from_slice(&(RAM_GPA + secondary_off).to_le_bytes());
        params[16..24].copy_from_slice(&context_id.to_le_bytes());
        params[24..32].copy_from_slice(&MMIO_B.to_le_bytes());
        ram.write(param_off, &params).expect("ram.write params");

        Arm64::set_boot_state(&machine, &boot).expect("set_boot_state");
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore powered-off");

        let kicker1 = machine2.vcpus[1].kicker();
        let powered_off_exit = std::thread::scope(|s| {
            let vcpu1 = s.spawn(|| machine2.vcpus[1].run());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !machine2.vcpus[1].is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            let running = machine2.vcpus[1].is_running();
            std::thread::sleep(Duration::from_millis(20));
            kicker1.kick();
            assert!(running, "restored powered-off vCPU 1 did not enter KVM_RUN");
            vcpu1.join().expect("vcpu 1 thread panicked")
        });
        assert_eq!(powered_off_exit, Ok(VmExit::Interrupted));
        // CPU_ON succeeds only for a vCPU that is off; a runnable one answers ALREADY_ON.
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored vcpu 0 cpu_on"),
            cpu_on_ok
        );
        drop(machine2);

        note("part 2: CPU_ON issued without running secondary survives restore".into());
        let (vm_cfg, vcpu_cfgs) = Arm64::decode_config(&cfg_bytes).expect("decode_config");
        let machine = Arm64::build(&kvm, &vm_cfg, &vcpu_cfgs).expect("Arm64::build");
        machine
            .vm
            .set_ram(0, RAM_GPA, &ram, false)
            .expect("vm.set_ram");

        assert_eq!(
            Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)"),
            vcpu1_mpidr
        );
        Arm64::set_boot_state(&machine, &boot).expect("set_boot_state");

        // Run only vCPU 0 so CPU_ON succeeds while vCPU 1 never enters KVM_RUN.
        assert_eq!(
            machine.vcpus[0].run().expect("run vcpu 0 cpu_on"),
            cpu_on_ok
        );
        assert!(!machine.vcpus[1].has_run());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        let (cfg_bytes2, state2) = save_machine(&machine);
        drop(machine);

        let machine3 = build_from_encoded_config(&kvm, &cfg_bytes2, &ram);
        Arm64::restore(&machine3, &state2).expect("restore after cpu_on");

        note("run restored secondary vCPU 1 and verify entry + context_id".into());
        assert_eq!(
            machine3.vcpus[1].run().expect("run restored vcpu 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 8,
                write: true,
                data: context_id.to_le_bytes(),
            }
        );

        drop(machine3);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

fn mask_counter_regs_in_blob(blob: &[u8], vcpu_count: usize) -> (Vec<u8>, usize) {
    const TIMER_CNT: u64 = 0x6030_0000_0013_df1a;
    const PTIMER_CNT: u64 = 0x6030_0000_0013_df01;

    let mut out = blob.to_vec();
    let sections = split_state_sections(blob);
    let mut masked_count = 0usize;

    for v in 0..vcpu_count {
        let (sec_hdr_pos, reg_sec) = sections[1 + v * 3 + 2];
        let payload_base = sec_hdr_pos + 4;
        let reg_count = u32::from_le_bytes(reg_sec[0..4].try_into().unwrap()) as usize;
        let mut off = 4usize;
        for _ in 0..reg_count {
            let id = u64::from_le_bytes(reg_sec[off..off + 8].try_into().unwrap());
            let val_len =
                u32::from_le_bytes(reg_sec[off + 8..off + 12].try_into().unwrap()) as usize;
            let val_start = payload_base + off + 12;
            if id == TIMER_CNT || id == PTIMER_CNT {
                out[val_start..val_start + val_len].fill(0);
                masked_count += 1;
            }
            off += 12 + val_len;
        }
        assert_eq!(off, reg_sec.len());
    }
    (out, masked_count)
}

#[test]
fn machine_arm64_save_restore_save_is_deterministic_except_counters() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build and run to non-default register state".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_two_stores_start,
            &raw const __rvisor_kvm_machine_arm64_two_stores_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");

        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("save 1".into());
        let (cfg_bytes, state1) = save_machine(&machine);
        drop(machine);

        note("restore then save 2 without running".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state1).expect("restore");
        let mut state2 = Vec::new();
        Arm64::save(&machine2, &mut state2).expect("save 2");

        assert_eq!(state1.len(), state2.len());
        let (masked1, count1) = mask_counter_regs_in_blob(&state1, 1);
        let (masked2, count2) = mask_counter_regs_in_blob(&state2, 1);
        assert!(
            count1 >= 1,
            "expected at least virtual counter register in blob"
        );
        assert_eq!(count1, count2);
        assert_eq!(
            masked1, masked2,
            "save -> restore -> save differed outside counter registers"
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_restore_refusals_and_save_while_running() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("capture valid 1-vcpu state".into());
        let Some((host, region, ram, src)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_two_stores_start,
            &raw const __rvisor_kvm_machine_arm64_two_stores_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &src,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: MMIO_A,
            },
        )
        .expect("set_boot_state");
        assert_eq!(
            src.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(src.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&src);
        drop(src);

        note("check config mismatch refusals".into());
        for bad_cfg in [
            Arm64VmConfig {
                ipa_bits: 36,
                ..DEFAULT_VM_CFG
            },
            Arm64VmConfig {
                gic_dist_addr: GIC_DIST_GPA + 0x1_0000,
                ..DEFAULT_VM_CFG
            },
            Arm64VmConfig {
                gic_redist_addr: GIC_REDIST_GPA + 0x4_0000,
                ..DEFAULT_VM_CFG
            },
        ] {
            let m = Arm64::build(&kvm, &bad_cfg, &[Arm64VcpuConfig]).expect("build mismatched cfg");
            assert_eq!(
                Arm64::restore(&m, &state),
                Err(PlatformError::InvalidArgument)
            );
        }

        let m2 = Arm64::build(&kvm, &DEFAULT_VM_CFG, &[Arm64VcpuConfig, Arm64VcpuConfig])
            .expect("build 2-vcpu");
        assert_eq!(
            Arm64::restore(&m2, &state),
            Err(PlatformError::InvalidArgument)
        );
        let mut state_2vcpu = Vec::new();
        Arm64::save(&m2, &mut state_2vcpu).expect("save 2-vcpu");
        drop(m2);

        note("check malformed state refusals on fresh dest, then valid restore".into());
        let dest = build_from_encoded_config(&kvm, &cfg_bytes, &ram);

        // Wrong vCPU count (2-vcpu blob into 1-vcpu dest).
        assert_eq!(
            Arm64::restore(&dest, &state_2vcpu),
            Err(PlatformError::InvalidArgument)
        );

        // Empty and partial magic.
        for trunc in 0..8 {
            assert_eq!(
                Arm64::restore(&dest, &state[..trunc]),
                Err(PlatformError::InvalidArgument)
            );
        }

        // Bad magic.
        let mut bad_magic = state.clone();
        bad_magic[..8].copy_from_slice(b"RVVA0002");
        assert_eq!(
            Arm64::restore(&dest, &bad_magic),
            Err(PlatformError::InvalidArgument)
        );
        bad_magic[..8].copy_from_slice(b"BADMAGIC");
        assert_eq!(
            Arm64::restore(&dest, &bad_magic),
            Err(PlatformError::InvalidArgument)
        );

        // Truncations at every section boundary, mid-length, empty payload, 1 byte in, and oversized.
        let sections = split_state_sections(&state);
        for &(boundary, payload) in &sections {
            assert_eq!(
                Arm64::restore(&dest, &state[..boundary]),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                Arm64::restore(&dest, &state[..boundary + 1]),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                Arm64::restore(&dest, &state[..boundary + 4]),
                Err(PlatformError::InvalidArgument)
            );
            if !payload.is_empty() {
                assert_eq!(
                    Arm64::restore(&dest, &state[..boundary + 5]),
                    Err(PlatformError::InvalidArgument)
                );
            }
            let mut oversized = state.clone();
            let bad_len = (payload.len() as u32).saturating_add(1);
            oversized[boundary..boundary + 4].copy_from_slice(&bad_len.to_le_bytes());
            assert_eq!(
                Arm64::restore(&dest, &oversized),
                Err(PlatformError::InvalidArgument)
            );
        }

        // One trailing byte.
        let mut trailing = state.clone();
        trailing.push(0);
        assert_eq!(
            Arm64::restore(&dest, &trailing),
            Err(PlatformError::InvalidArgument)
        );

        // Disallowed coprocessor class (0x0015 = SVE) in register list.
        {
            let (reg_sec_hdr, reg_sec) = sections[3];
            let payload_base = reg_sec_hdr + 4;
            let first_id = u64::from_le_bytes(reg_sec[4..12].try_into().unwrap());
            let bad_id = (first_id & !0x0000_0000_0fff_0000) | (0x0015u64 << 16);
            let mut bad_coproc = state.clone();
            bad_coproc[payload_base + 4..payload_base + 12].copy_from_slice(&bad_id.to_le_bytes());
            assert_eq!(
                Arm64::restore(&dest, &bad_coproc),
                Err(PlatformError::InvalidArgument)
            );

            // Value length mismatch with register id's size field.
            let len0 = u32::from_le_bytes(reg_sec[12..16].try_into().unwrap()) as usize;
            let mut bad_val_len = Vec::with_capacity(state.len());
            bad_val_len.extend_from_slice(&state[..reg_sec_hdr]);
            let new_sec_len = (reg_sec.len() - 1) as u32;
            bad_val_len.extend_from_slice(&new_sec_len.to_le_bytes());
            bad_val_len.extend_from_slice(&reg_sec[..12]);
            bad_val_len.extend_from_slice(&((len0 - 1) as u32).to_le_bytes());
            bad_val_len.extend_from_slice(&reg_sec[16..16 + len0 - 1]);
            bad_val_len.extend_from_slice(&reg_sec[16 + len0..]);
            bad_val_len.extend_from_slice(&state[payload_base + reg_sec.len()..]);
            assert_eq!(
                Arm64::restore(&dest, &bad_val_len),
                Err(PlatformError::InvalidArgument)
            );

            // Swapped order of first two register entries.
            let entry0_end = 4 + 12 + len0;
            let len1 =
                u32::from_le_bytes(reg_sec[entry0_end + 8..entry0_end + 12].try_into().unwrap())
                    as usize;
            let entry1_end = entry0_end + 12 + len1;
            let mut swapped = state.clone();
            swapped[payload_base + 4..payload_base + 4 + (entry1_end - entry0_end)]
                .copy_from_slice(&reg_sec[entry0_end..entry1_end]);
            swapped[payload_base + 4 + (entry1_end - entry0_end)..payload_base + entry1_end]
                .copy_from_slice(&reg_sec[4..entry0_end]);
            assert_eq!(
                Arm64::restore(&dest, &swapped),
                Err(PlatformError::InvalidArgument)
            );
        }

        // Destination must still be completely usable for a valid restore.
        note("valid restore succeeds on untouched destination".into());
        Arm64::restore(&dest, &state).expect("valid restore after refusals");
        assert_eq!(
            dest.vcpus[0].run().expect("run restored dest"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0x22, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        // Restore refused after a vCPU has run.
        note("restore refused after vcpu has run".into());
        assert_eq!(dest.vcpus[0].settle(), Ok(None));
        assert_eq!(
            Arm64::restore(&dest, &state),
            Err(PlatformError::InvalidArgument)
        );
        drop(dest);

        // Save, flush, and settle refused while a vCPU is inside `run`.
        note("save refused while vcpu is running".into());
        let flag_off: u64 = 0x2000;
        let spin_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_spin_start,
            &raw const __rvisor_kvm_machine_arm64_spin_end,
        );
        ram.write(0, spin_code).expect("ram.write spin");
        ram.write(flag_off, &[0]).expect("clear flag");

        let running_m = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::set_boot_state(
            &running_m,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + flag_off,
            },
        )
        .expect("set_boot_state spin");
        let kicker = running_m.vcpus[0].kicker();

        std::thread::scope(|s| {
            let runner = s.spawn(|| running_m.vcpus[0].run());
            let mut flag = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                ram.read(flag_off, &mut flag).expect("ram.read flag");
                if flag[0] == 1 && running_m.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let flush_res = Arm64::flush_to_guest_ram(&running_m);
            let settle_res = running_m.vcpus[0].settle();
            let mut out_buf = vec![0x55];
            let save_res = Arm64::save(&running_m, &mut out_buf);
            kicker.kick();

            assert_eq!(flag[0], 1, "guest did not enter spin loop");
            assert_eq!(flush_res, Err(PlatformError::InvalidArgument));
            assert_eq!(settle_res, Err(PlatformError::InvalidArgument));
            assert_eq!(save_res, Err(PlatformError::InvalidArgument));
            assert_eq!(out_buf, vec![0x55]);
            assert_eq!(
                runner.join().expect("runner panicked"),
                Ok(VmExit::Interrupted)
            );
        });

        drop(running_m);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

fn load_nisv_guest(ram: &GuestRam, vbar_off: u64) {
    let main_code = asm_bytes(
        &raw const __rvisor_kvm_machine_arm64_nisv_ldp_start,
        &raw const __rvisor_kvm_machine_arm64_nisv_ldp_end,
    );
    let sync_handler = asm_bytes(
        &raw const __rvisor_kvm_machine_arm64_nisv_sync_handler_start,
        &raw const __rvisor_kvm_machine_arm64_nisv_sync_handler_end,
    );
    assert!(sync_handler.len() <= 0x80);
    ram.write(0, main_code).expect("ram.write nisv main");
    ram.write(vbar_off + 0x200, sync_handler)
        .expect("ram.write nisv sync handler");
}

#[test]
fn machine_arm64_nisv_inject_external_data_abort() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let vbar_off: u64 = 0x2000;
        load_nisv_guest(&ram, vbar_off);
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        assert_eq!(
            Arm64::inject_external_data_abort(&machine.vcpus[0]),
            Err(PlatformError::InvalidArgument),
            "a vCPU that never ran has no fault to answer"
        );

        note("run until NISV exit".into());
        match machine.vcpus[0].run().expect("run nisv") {
            VmExit::Nisv { esr_iss, fault_ipa } => {
                assert_eq!(
                    esr_iss & (1u64 << 24),
                    0,
                    "expected ESR_EL2.ISV (bit 24) clear, got esr_iss={esr_iss:#x}"
                );
                assert_eq!(
                    fault_ipa, NISV_FAULT_GPA,
                    "unexpected fault_ipa={fault_ipa:#x} (esr_iss={esr_iss:#x})"
                );
            }
            other => panic!("expected VmExit::Nisv, got {other:?}"),
        }

        note("inject external data abort and verify guest handler sees ESR_EL1 and FAR_EL1".into());
        Arm64::inject_external_data_abort(&machine.vcpus[0]).expect("inject_external_data_abort");
        assert_eq!(
            Arm64::inject_external_data_abort(&machine.vcpus[0]),
            Err(PlatformError::InvalidArgument),
            "one injection per fault"
        );

        let esr_el1 = match machine.vcpus[0].run().expect("run esr_el1 report") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 8,
                write: true,
                data,
            } => u64::from_le_bytes(data),
            other => panic!("expected ESR_EL1 MMIO write at MMIO_A, got {other:?}"),
        };
        assert_eq!(
            Arm64::inject_external_data_abort(&machine.vcpus[0]),
            Err(PlatformError::InvalidArgument),
            "an MMIO exit is not a fault to answer"
        );
        let ec = (esr_el1 >> 26) & 0x3f;
        let dfsc = esr_el1 & 0x3f;
        assert_eq!(
            ec, 0x25,
            "expected EC=0x25 (data abort from current EL), got {ec:#x} (esr_el1={esr_el1:#x})"
        );
        assert_eq!(
            dfsc, 0x10,
            "expected DFSC=0x10 (synchronous external abort), got {dfsc:#x} (esr_el1={esr_el1:#x})"
        );

        let far_el1 = match machine.vcpus[0].run().expect("run far_el1 report") {
            VmExit::Mmio {
                addr,
                len: 8,
                write: true,
                data,
            } if addr == MMIO_A + 8 => u64::from_le_bytes(data),
            other => panic!("expected FAR_EL1 MMIO write at MMIO_A + 8, got {other:?}"),
        };
        assert_eq!(far_el1, NISV_FAULT_GPA);

        note("run shutdown".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_nisv_without_injection_repeats_same_exit() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let vbar_off: u64 = 0x2000;
        load_nisv_guest(&ram, vbar_off);
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("first NISV exit".into());
        let first = machine.vcpus[0].run().expect("run 1");
        let (esr1, ipa1) = match first {
            VmExit::Nisv { esr_iss, fault_ipa } => (esr_iss, fault_ipa),
            other => panic!("expected VmExit::Nisv, got {other:?}"),
        };
        assert_eq!(esr1 & (1u64 << 24), 0);
        assert_eq!(ipa1, NISV_FAULT_GPA);

        note("second run without injection repeats NISV".into());
        let second = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            second,
            VmExit::Nisv {
                esr_iss: esr1,
                fault_ipa: ipa1,
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_save_after_nisv_and_settle_restores_to_the_same_fault() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let vbar_off: u64 = 0x2000;
        load_nisv_guest(&ram, vbar_off);
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("run until NISV exit".into());
        let first = machine.vcpus[0].run().expect("run nisv");
        let (esr1, ipa1) = match first {
            VmExit::Nisv { esr_iss, fault_ipa } => (esr_iss, fault_ipa),
            other => panic!("expected VmExit::Nisv, got {other:?}"),
        };
        assert_eq!(esr1 & (1u64 << 24), 0);
        assert_eq!(ipa1, NISV_FAULT_GPA);

        note("save needs settle, as after any exit".into());
        let mut refused = Vec::new();
        assert_eq!(
            Arm64::save(&machine, &mut refused),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(
            Arm64::inject_external_data_abort(&machine.vcpus[0]),
            Err(PlatformError::InvalidArgument),
            "settle forfeits the injection"
        );
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore and expect NISV again at the same address".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored nisv"),
            VmExit::Nisv {
                esr_iss: esr1,
                fault_ipa: ipa1,
            }
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_injected_abort_survives_settle_save_and_restore() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let vbar_off: u64 = 0x2000;
        load_nisv_guest(&ram, vbar_off);
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + vbar_off,
            },
        )
        .expect("set_boot_state");

        note("run until NISV exit, inject, settle, save".into());
        assert!(matches!(
            machine.vcpus[0].run().expect("run nisv"),
            VmExit::Nisv { fault_ipa, .. } if fault_ipa == NISV_FAULT_GPA
        ));
        Arm64::inject_external_data_abort(&machine.vcpus[0]).expect("inject_external_data_abort");
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        drop(machine);

        note("restore: the guest takes the abort, not the fault again".into());
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram);
        Arm64::restore(&machine2, &state).expect("restore");
        let esr_el1 = match machine2.vcpus[0].run().expect("run esr_el1 report") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 8,
                write: true,
                data,
            } => u64::from_le_bytes(data),
            other => panic!("expected ESR_EL1 MMIO write at MMIO_A, got {other:?}"),
        };
        assert_eq!((esr_el1 >> 26) & 0x3f, 0x25, "esr_el1={esr_el1:#x}");
        assert_eq!(esr_el1 & 0x3f, 0x10, "esr_el1={esr_el1:#x}");
        let far_el1 = match machine2.vcpus[0].run().expect("run far_el1 report") {
            VmExit::Mmio {
                addr,
                len: 8,
                write: true,
                data,
            } if addr == MMIO_A + 8 => u64::from_le_bytes(data),
            other => panic!("expected FAR_EL1 MMIO write at MMIO_A + 8, got {other:?}"),
        };
        assert_eq!(far_el1, NISV_FAULT_GPA);
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(machine2);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_inject_external_data_abort_refused_while_running() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let Some((host, region, ram, machine)) = try_build_with_ram(&kvm, 1) else {
            return;
        };
        let flag_off: u64 = 0x2000;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_spin_start,
            &raw const __rvisor_kvm_machine_arm64_spin_end,
        );
        ram.write(0, code).expect("ram.write spin");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + flag_off,
            },
        )
        .expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        note("spin and attempt inject_external_data_abort from another thread".into());
        std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            let mut flag = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                ram.read(flag_off, &mut flag).expect("ram.read flag");
                if flag[0] == 1 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let inject_res = Arm64::inject_external_data_abort(&machine.vcpus[0]);
            kicker.kick();
            assert_eq!(flag[0], 1, "guest did not enter spin loop");
            assert_eq!(
                inject_res,
                Err(PlatformError::InvalidArgument),
                "inject_external_data_abort must refuse a vCPU inside run"
            );
            assert_eq!(
                runner.join().expect("runner panicked"),
                Ok(VmExit::Interrupted)
            );
        });

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_reports_pages_the_guest_wrote() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 32 * page)
        else {
            return;
        };

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[
                4,
                MMIO_A,
                RAM_GPA + 3 * page_u64,
                0x11,
                RAM_GPA + 5 * page_u64 + 0x10,
                0x22,
                RAM_GPA + 10 * page_u64,
                0x33,
                RAM_GPA + 15 * page_u64,
                0x44,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        let expected: BTreeSet<DirtyPage> = [3, 5, 10, 15]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected);

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        let mut byte = [0u8; 1];
        for (off, want) in [
            (3 * page_u64, 0x11),
            (5 * page_u64 + 0x10, 0x22),
            (10 * page_u64, 0x33),
            (15 * page_u64, 0x44),
        ] {
            ram.read(off, &mut byte).expect("ram.read");
            assert_eq!(byte, [want]);
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_reports_pages_written_through_guest_ram() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 8 * page) else {
            return;
        };
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("write single byte, cross-page range, and exact page-boundary range".into());
        ram.write(page_u64 + 7, &[0xaa]).expect("write 1 byte");
        ram.write(3 * page_u64 - 2, &[0xbb, 0xcc, 0xdd, 0xee])
            .expect("write crossing boundary");
        let to_boundary = vec![0x11u8; page - 100];
        ram.write(5 * page_u64 + 100, &to_boundary)
            .expect("write ending at page boundary");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        assert_eq!(
            dirty,
            vec![
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 2 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 0, page: 5 },
            ]
        );

        note("read records nothing".into());
        let mut buf = vec![0u8; 8 * page];
        ram.read(0, &mut buf).expect("read all");
        let mut after_read = Vec::new();
        machine
            .take_dirty(&mut after_read)
            .expect("take_dirty after read");
        assert!(after_read.is_empty());

        note("pre-existing entries in out are left untouched".into());
        let sentinel = DirtyPage { slot: 99, page: 42 };
        let mut with_prefix = vec![sentinel];
        ram.write(7 * page_u64, &[0x55]).expect("write page 7");
        machine
            .take_dirty(&mut with_prefix)
            .expect("take_dirty with prefix");
        assert_eq!(with_prefix, vec![sentinel, DirtyPage { slot: 0, page: 7 }]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_is_the_union_of_guest_and_device_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 16 * page)
        else {
            return;
        };

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[
                2,
                MMIO_A,
                RAM_GPA + 2 * page_u64,
                0x11,
                RAM_GPA + 4 * page_u64,
                0x22,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("guest writes pages 2 and 4".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("monitor writes pages 4 (overlap) and 6".into());
        ram.write(4 * page_u64 + 0x100, &[0x33])
            .expect("ram.write page 4");
        ram.write(6 * page_u64, &[0x44]).expect("ram.write page 6");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let expected: BTreeSet<DirtyPage> = [2, 4, 6]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected);
        assert_eq!(
            dirty
                .iter()
                .filter(|&&d| d == DirtyPage { slot: 0, page: 4 })
                .count(),
            1
        );

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(dirty2.is_empty());

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_ignores_writes_before_tracking_started() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 16 * page)
        else {
            return;
        };

        ram.write(2 * page_u64, &[0x11])
            .expect("device write before");
        ram.write(3 * page_u64, &[0x22])
            .expect("device write before");

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[
                2,
                MMIO_A,
                RAM_GPA + 4 * page_u64,
                0x33,
                RAM_GPA + 5 * page_u64,
                0x44,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("guest writes before tracking".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        ram.write(6 * page_u64, &[0x55])
            .expect("device write before start");

        note("start tracking and take".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        assert!(dirty.is_empty(), "expected no dirty pages, got {dirty:?}");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_ring_full_exit_is_resumable() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(90), move |note| {
        const FIRST_TARGET_PAGE: u64 = 4;
        // Exceeds the 4096-entry (64 KiB) per-vCPU dirty ring.
        const TARGET_PAGES: u64 = 5120;
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let total_pages = (FIRST_TARGET_PAGE + TARGET_PAGES) as usize;

        note("build guest for ring overflow".into());
        let Some((host, region, ram, machine)) =
            try_build_with_ram_bytes(&kvm, 1, total_pages * page)
        else {
            return;
        };

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_stride_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_stride_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[
                RAM_GPA + FIRST_TARGET_PAGE * page_u64,
                page_u64,
                TARGET_PAGES,
                0x5a,
                MMIO_A,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("run until mmio exit, harvesting on DirtyRingFull".into());
        let mut ring_full_exits = 0usize;
        let mut all_dirty: BTreeSet<DirtyPage> = BTreeSet::new();
        loop {
            match machine.vcpus[0].run().expect("run") {
                VmExit::DirtyRingFull => {
                    ring_full_exits += 1;
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty on DirtyRingFull");
                    all_dirty.extend(batch);
                }
                VmExit::Mmio {
                    addr: MMIO_A,
                    len: 1,
                    write: true,
                    data: [0xdd, 0, 0, 0, 0, 0, 0, 0],
                } => break,
                other => panic!("unexpected exit: {other:?}"),
            }
        }
        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        all_dirty.extend(final_batch);

        eprintln!(
            "machine_arm64_dirty_ring_full_exit_is_resumable: DirtyRingFull exits = {ring_full_exits}, total dirty pages = {}, page_bytes = {page}",
            all_dirty.len()
        );
        assert!(
            ring_full_exits >= 1,
            "expected at least one VmExit::DirtyRingFull"
        );

        let reported: Vec<DirtyPage> = all_dirty.into_iter().collect();
        let expected: BTreeSet<DirtyPage> = (FIRST_TARGET_PAGE..FIRST_TARGET_PAGE + TARGET_PAGES)
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&reported, &expected);

        let mut first_byte = [0u8; 1];
        let mut last_byte = [0u8; 1];
        ram.read(FIRST_TARGET_PAGE * page_u64, &mut first_byte)
            .expect("read first written page");
        ram.read(
            (FIRST_TARGET_PAGE + TARGET_PAGES - 1) * page_u64,
            &mut last_byte,
        )
        .expect("read last written page");
        assert_eq!(first_byte, [0x5a]);
        assert_eq!(last_byte, [0x5a]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_take_dirty_while_a_vcpu_runs() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 4 * page) else {
            return;
        };

        let target_off = 2 * page_u64;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_spin_writer_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_spin_writer_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + target_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        let kicker = machine.vcpus[0].kicker();
        let mut observed: BTreeSet<DirtyPage> = BTreeSet::new();
        std::thread::scope(|s| {
            note("spawn spinning writer vcpu".into());
            let runner = s.spawn(|| {
                let mut vcpu_dirty = Vec::new();
                loop {
                    match machine.vcpus[0].run().expect("run") {
                        VmExit::DirtyRingFull => {
                            machine
                                .take_dirty(&mut vcpu_dirty)
                                .expect("take_dirty in vcpu thread");
                        }
                        VmExit::Interrupted => break,
                        other => panic!("unexpected exit: {other:?}"),
                    }
                }
                vcpu_dirty
            });
            // Declared after `runner` so drop kicks the vCPU before `scope` joins `runner`.
            let mut kick_guard = KickOnDrop::new(kicker.clone());

            note("wait for guest to start writing page 2".into());
            let mut val = [0u8; 8];
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                ram.read(target_off, &mut val).expect("ram.read");
                if val != [0u8; 8] && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_ne!(val, [0u8; 8], "guest did not write page 2");
            assert!(machine.vcpus[0].is_running());

            note("call take_dirty repeatedly while vcpu runs".into());
            let mut takes = 0usize;
            let mut takes_while_running = 0usize;
            let mut takes_reporting_the_page = 0usize;
            let take_deadline = Instant::now() + Duration::from_secs(15);
            while (takes < 8 || takes_reporting_the_page < 2) && Instant::now() < take_deadline {
                if machine.vcpus[0].is_running() {
                    takes_while_running += 1;
                }
                let mut batch = Vec::new();
                machine
                    .take_dirty(&mut batch)
                    .expect("take_dirty while running");
                takes += 1;
                if batch.contains(&DirtyPage { slot: 0, page: 2 }) {
                    takes_reporting_the_page += 1;
                }
                observed.extend(batch);
                if takes < 8 || takes_reporting_the_page < 2 {
                    let mut prev = [0u8; 8];
                    ram.read(target_off, &mut prev).expect("ram.read prev");
                    let mut cur = prev;
                    while cur == prev && Instant::now() < take_deadline {
                        std::thread::yield_now();
                        ram.read(target_off, &mut cur).expect("ram.read cur");
                    }
                    assert_ne!(
                        cur, prev,
                        "guest counter at page 2 did not advance after take_dirty"
                    );
                }
            }
            assert!(takes_while_running >= 1);
            assert!(
                takes_reporting_the_page >= 2,
                "a page the guest keeps writing must be reported again after each take"
            );

            note("kick vcpu and collect final take".into());
            kicker.kick();
            kick_guard.disarm();
            let vcpu_dirty = runner.join().expect("vcpu thread panicked");
            observed.extend(vcpu_dirty);
        });

        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        observed.extend(final_batch);

        let reported: Vec<DirtyPage> = observed.into_iter().collect();
        let expected: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 2 }].into();
        assert_dirty_set(&reported, &expected);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_covers_ram_added_after_tracking_started() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some(machine) = try_build_machine(&kvm, 1) else {
            return;
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region0 = host.alloc_backing(4 * page).expect("alloc region0");
        let region1 = host.alloc_backing(4 * page).expect("alloc region1");
        let ram0 = GuestRam::map(&registry, region0.id).expect("map ram0");
        let ram1 = GuestRam::map(&registry, region1.id).expect("map ram1");

        machine
            .vm
            .set_ram(0, RAM_GPA, &ram0, false)
            .expect("set_ram slot 0");

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram0.write(0, code).expect("ram0.write code");
        write_u64s(&ram0, param_off, &[1, MMIO_A, SLOT1_GPA + page_u64, 0x77]);
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("start tracking before slot 1 is added".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        // Pre-existing written bit on ram1 is kept when set_ram attaches it while tracking.
        ram1.write(3 * page_u64, &[0x99])
            .expect("ram1.write page 3 before set_ram");
        machine
            .vm
            .set_ram(1, SLOT1_GPA, &ram1, false)
            .expect("set_ram slot 1 after start");
        ram1.write(2 * page_u64, &[0x88])
            .expect("ram1.write page 2 after set_ram");

        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let expected: BTreeSet<DirtyPage> = [1, 2, 3]
            .into_iter()
            .map(|p| DirtyPage { slot: 1, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected);

        let mut byte = [0u8; 1];
        ram1.read(page_u64, &mut byte).expect("ram1.read page 1");
        assert_eq!(byte, [0x77]);

        drop(machine);
        drop(ram1);
        drop(ram0);
        host.release_region(region1.id).expect("release region1");
        host.release_region(region0.id).expect("release region0");
    });
}

#[test]
fn machine_arm64_dirty_read_only_slot_reports_no_guest_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let Some(machine) = try_build_machine(&kvm, 1) else {
            return;
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let rw_region = host.alloc_backing(2 * page).expect("alloc rw");
        let ro_region = host.alloc_backing(page).expect("alloc ro");
        let rw_ram = GuestRam::map(&registry, rw_region.id).expect("map rw");
        let ro_ram = GuestRam::map(&registry, ro_region.id).expect("map ro");

        machine
            .vm
            .set_ram(0, RAM_GPA, &rw_ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, SLOT1_GPA, &ro_ram, true)
            .expect("set_ram slot 1 ro");

        ro_ram.write(0, &[0x5c]).expect("ro_ram.write");
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_ro_read_write_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_ro_read_write_end,
        );
        rw_ram.write(0, code).expect("rw_ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: SLOT1_GPA,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("guest reads ro slot and reports value".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [0x5c, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        // Plain data store to a KVM_MEM_READONLY slot exits to userspace as KVM_EXIT_MMIO.
        note("guest write to ro slot exits as MMIO".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Mmio {
                addr: SLOT1_GPA,
                len: 1,
                write: true,
                data: [0x99, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        assert_dirty_set(&dirty, &BTreeSet::new());

        let mut byte = [0u8; 1];
        ro_ram.read(0, &mut byte).expect("ro_ram.read");
        assert_eq!(byte, [0x5c]);

        drop(machine);
        drop(ro_ram);
        drop(rw_ram);
        host.release_region(ro_region.id).expect("release ro");
        host.release_region(rw_region.id).expect("release rw");
    });
}

#[test]
fn machine_arm64_dirty_tracking_state_errors() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 4 * page) else {
            return;
        };

        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_loop_write_and_mmio_end,
        );
        ram.write(0, code).expect("ram.write code");
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + 2 * page_u64,
            },
        )
        .expect("set_boot_state");

        note("errors before start".into());
        let sentinel = DirtyPage { slot: 7, page: 7 };
        let mut out = vec![sentinel];
        assert_eq!(
            machine.take_dirty(&mut out),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(out, vec![sentinel]);
        assert_eq!(
            machine.stop_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );

        note("start twice fails".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking 1");
        assert_eq!(
            machine.start_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );

        note("stop then errors".into());
        machine.stop_dirty_tracking().expect("stop_dirty_tracking");
        assert_eq!(
            machine.stop_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine.take_dirty(&mut out),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(out, vec![sentinel]);

        note("writes while stopped are ignored after restart".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run while stopped"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        ram.write(3 * page_u64, &[0xab])
            .expect("device write while stopped");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking 2");
        let mut after_restart = Vec::new();
        machine
            .take_dirty(&mut after_restart)
            .expect("take_dirty after restart");
        assert!(
            after_restart.is_empty(),
            "expected empty take after restart, got {after_restart:?}"
        );

        note("writes after restart are reported".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run after restart"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        let mut dirty = Vec::new();
        machine
            .take_dirty(&mut dirty)
            .expect("take_dirty after run");
        assert_eq!(dirty, vec![DirtyPage { slot: 0, page: 2 }]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_same_ram_in_two_slots_is_reported_under_both() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some(machine) = try_build_machine(&kvm, 1) else {
            return;
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(4 * page).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        machine
            .vm
            .set_ram(0, RAM_GPA, &ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, SLOT1_GPA, &ram, false)
            .expect("set_ram slot 1");

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[
                2,
                MMIO_A,
                RAM_GPA + 2 * page_u64,
                0x77,
                SLOT1_GPA + 3 * page_u64,
                0x88,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("device writes report under both slots".into());
        ram.write(page_u64, &[0x42]).expect("write page 1");
        ram.write(3 * page_u64, &[0x99]).expect("write page 3");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        assert_eq!(
            dirty,
            vec![
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 1, page: 1 },
                DirtyPage { slot: 1, page: 3 },
            ]
        );

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(dirty2.is_empty());

        note("guest writes through either slot report under both slots".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut guest_dirty = Vec::new();
        machine
            .take_dirty(&mut guest_dirty)
            .expect("take_dirty after guest write");
        let expected: BTreeSet<DirtyPage> = [
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 0, page: 3 },
            DirtyPage { slot: 1, page: 2 },
            DirtyPage { slot: 1, page: 3 },
        ]
        .into();
        assert_dirty_set(&guest_dirty, &expected);

        let mut b2 = [0u8; 1];
        let mut b3 = [0u8; 1];
        ram.read(2 * page_u64, &mut b2).expect("read page 2");
        ram.read(3 * page_u64, &mut b3).expect("read page 3");
        assert_eq!(b2, [0x77]);
        assert_eq!(b3, [0x88]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_restored_machine_starts_untracked_and_can_be_tracked() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build and run source machine with tracking active".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 4 * page) else {
            return;
        };

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_checkpoint_then_write_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[RAM_GPA + 2 * page_u64, RAM_GPA + 3 * page_u64],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking on source");
        assert_eq!(
            machine.vcpus[0].run().expect("run source"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (cfg_bytes, state) = save_machine(&machine);
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into fresh machine and verify tracking starts off".into());
        let registry2 = Arc::new(BackingRegistry::new());
        let host2 = LinuxHost::with_registry(Arc::clone(&registry2));
        let region2 = host2.alloc_backing(4 * page).expect("alloc_backing 2");
        let ram2 = GuestRam::map(&registry2, region2.id).expect("GuestRam::map 2");
        ram2.write(0, &ram_bytes).expect("ram2.write");
        let machine2 = build_from_encoded_config(&kvm, &cfg_bytes, &ram2);
        Arm64::restore(&machine2, &state).expect("restore");

        let mut dirty = Vec::new();
        assert_eq!(
            machine2.take_dirty(&mut dirty),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine2.stop_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );

        note("start tracking on restored machine and run".into());
        machine2
            .start_dirty_tracking()
            .expect("start_dirty_tracking on restored");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [2, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        machine2
            .take_dirty(&mut dirty)
            .expect("take_dirty on restored");
        let expected: BTreeSet<DirtyPage> = [2, 3]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected);
        assert_eq!(
            machine2.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        let mut b2 = [0u8; 1];
        let mut b3 = [0u8; 1];
        ram2.read(2 * page_u64, &mut b2).expect("read page 2");
        ram2.read(3 * page_u64, &mut b3).expect("read page 3");
        assert_eq!(b2, [0x55]);
        assert_eq!(b3, [0x66]);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region 2");
    });
}

#[test]
fn machine_arm64_two_vcpus_dirty_concurrently_and_both_fill_their_rings() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(120), move |note| {
        const FIRST_TARGET_PAGE: u64 = 4;
        // Exceeds the 4096-entry (64 KiB) per-vCPU dirty ring.
        const PAGES_PER_VCPU: u64 = 5120;
        const VCPU1_FIRST_PAGE: u64 = FIRST_TARGET_PAGE + PAGES_PER_VCPU;
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let total_pages = (FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU) as usize;

        note("build 2-vcpu machine".into());
        let Some((host, region, ram, machine)) =
            try_build_with_ram_bytes(&kvm, 2, total_pages * page)
        else {
            return;
        };

        let vcpu1_mpidr = Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)");
        let sec_code_off: u64 = 0x400;
        let boot_param_off: u64 = 0x800;
        let sec_param_off: u64 = 0x900;
        let ready_flag_off: u64 = page_u64;

        let boot_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_two_vcpu_boot_end,
        );
        let sec_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_two_vcpu_secondary_end,
        );
        ram.write(0, boot_code).expect("ram.write boot");
        ram.write(sec_code_off, sec_code)
            .expect("ram.write secondary");
        ram.write(ready_flag_off, &[0]).expect("clear ready flag");

        write_u64s(
            &ram,
            boot_param_off,
            &[
                vcpu1_mpidr,
                RAM_GPA + sec_code_off,
                RAM_GPA + sec_param_off,
                RAM_GPA + FIRST_TARGET_PAGE * page_u64,
                page_u64,
                PAGES_PER_VCPU,
                RAM_GPA + ready_flag_off,
                MMIO_A,
            ],
        );
        write_u64s(
            &ram,
            sec_param_off,
            &[
                RAM_GPA + VCPU1_FIRST_PAGE * page_u64,
                page_u64,
                PAGES_PER_VCPU,
                RAM_GPA + ready_flag_off,
                MMIO_B,
            ],
        );

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + boot_param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        let kicker0 = machine.vcpus[0].kicker();
        let kicker1 = machine.vcpus[1].kicker();
        let abort = AtomicBool::new(false);

        struct AbortPeerOnDrop<'a> {
            abort: &'a AtomicBool,
            peer: Kicker,
            done: bool,
        }

        impl Drop for AbortPeerOnDrop<'_> {
            fn drop(&mut self) {
                if !self.done {
                    self.abort.store(true, Ordering::Release);
                    self.peer.kick();
                }
            }
        }

        note("run both vcpus concurrently until each fills its dirty ring".into());
        let ((ring_full_0, last_val_0, dirty_0), (ring_full_1, last_val_1, dirty_1)) =
            std::thread::scope(|s| {
                let t0 = s.spawn(|| {
                    let mut guard = AbortPeerOnDrop {
                        abort: &abort,
                        peer: kicker1.clone(),
                        done: false,
                    };
                    let mut ring_full = 0usize;
                    let mut local_dirty = Vec::new();
                    loop {
                        match machine.vcpus[0].run().expect("run vcpu 0") {
                            VmExit::DirtyRingFull => {
                                ring_full += 1;
                                machine
                                    .take_dirty(&mut local_dirty)
                                    .expect("vcpu 0 take_dirty");
                            }
                            VmExit::Mmio {
                                addr: MMIO_A,
                                len: 1,
                                write: true,
                                data,
                            } => {
                                if ring_full >= 1 {
                                    guard.done = true;
                                    return (ring_full, data[0], local_dirty);
                                }
                            }
                            VmExit::Interrupted => {
                                if abort.load(Ordering::Acquire) {
                                    guard.done = true;
                                    return (ring_full, 0, local_dirty);
                                }
                            }
                            other => panic!("unexpected vcpu 0 exit: {other:?}"),
                        }
                    }
                });

                let t1 = s.spawn(|| {
                    let mut guard = AbortPeerOnDrop {
                        abort: &abort,
                        peer: kicker0.clone(),
                        done: false,
                    };
                    let mut ring_full = 0usize;
                    let mut local_dirty = Vec::new();
                    loop {
                        match machine.vcpus[1].run().expect("run vcpu 1") {
                            VmExit::DirtyRingFull => {
                                ring_full += 1;
                                machine
                                    .take_dirty(&mut local_dirty)
                                    .expect("vcpu 1 take_dirty");
                            }
                            VmExit::Mmio {
                                addr: MMIO_B,
                                len: 1,
                                write: true,
                                data,
                            } => {
                                if ring_full >= 1 {
                                    guard.done = true;
                                    return (ring_full, data[0], local_dirty);
                                }
                            }
                            VmExit::Interrupted => {
                                if abort.load(Ordering::Acquire) {
                                    guard.done = true;
                                    return (ring_full, 0, local_dirty);
                                }
                            }
                            other => panic!("unexpected vcpu 1 exit: {other:?}"),
                        }
                    }
                });

                (
                    t0.join().expect("t0 panicked"),
                    t1.join().expect("t1 panicked"),
                )
            });

        assert!(ring_full_0 >= 1, "vcpu 0 did not hit DirtyRingFull");
        assert!(ring_full_1 >= 1, "vcpu 1 did not hit DirtyRingFull");

        note("settle both vcpus and take final dirty set".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(machine.vcpus[1].settle(), Ok(None));
        Arm64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut final_dirty = Vec::new();
        machine
            .take_dirty(&mut final_dirty)
            .expect("final take_dirty");

        let mut all_dirty: BTreeSet<DirtyPage> = BTreeSet::new();
        all_dirty.extend(dirty_0);
        all_dirty.extend(dirty_1);
        all_dirty.extend(final_dirty);

        eprintln!(
            "machine_arm64_two_vcpus_dirty_concurrently_and_both_fill_their_rings: ring_full_0={ring_full_0}, ring_full_1={ring_full_1}, total dirty pages={}",
            all_dirty.len()
        );

        let reported: Vec<DirtyPage> = all_dirty.into_iter().collect();
        let mut expected: BTreeSet<DirtyPage> = (FIRST_TARGET_PAGE
            ..FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU)
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        expected.insert(DirtyPage { slot: 0, page: 1 });
        assert_dirty_set(&reported, &expected);

        let mut b = [0u8; 1];
        ram.read(FIRST_TARGET_PAGE * page_u64, &mut b)
            .expect("read vcpu 0 first page");
        assert_eq!(b, [last_val_0]);
        ram.read((VCPU1_FIRST_PAGE - 1) * page_u64, &mut b)
            .expect("read vcpu 0 last page");
        assert_eq!(b, [last_val_0]);
        ram.read(VCPU1_FIRST_PAGE * page_u64, &mut b)
            .expect("read vcpu 1 first page");
        assert_eq!(b, [last_val_1]);
        ram.read(
            (FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU - 1) * page_u64,
            &mut b,
        )
        .expect("read vcpu 1 last page");
        assert_eq!(b, [last_val_1]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_flush_and_save_add_no_dirty_pages() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build 2-vcpu machine".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 2, 4 * page) else {
            return;
        };

        let vcpu1_mpidr = Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)");
        let sec_code_off: u64 = 0x400;
        let boot_param_off: u64 = 0x800;
        let sec_param_off: u64 = 0x900;

        let boot_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_flush_save_boot_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_flush_save_boot_end,
        );
        let sec_code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_flush_save_secondary_end,
        );
        ram.write(0, boot_code).expect("ram.write boot");
        ram.write(sec_code_off, sec_code)
            .expect("ram.write secondary");

        write_u64s(
            &ram,
            boot_param_off,
            &[
                vcpu1_mpidr,
                RAM_GPA + sec_code_off,
                RAM_GPA + sec_param_off,
                RAM_GPA + 2 * page_u64,
                MMIO_A,
            ],
        );
        write_u64s(&ram, sec_param_off, &[RAM_GPA + 3 * page_u64, MMIO_B]);

        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + boot_param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("run both vcpus to MMIO exit".into());
        let kicker1 = machine.vcpus[1].kicker();
        let (exit0, exit1) = std::thread::scope(|s| {
            let t1 = s.spawn(|| machine.vcpus[1].run());
            let mut kick1 = KickOnDrop::new(kicker1.clone());
            let e0 = machine.vcpus[0].run();
            let want0 = VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            };
            if e0 != Ok(want0) {
                kicker1.kick();
            }
            let e1 = t1.join().expect("vcpu 1 thread panicked");
            kick1.disarm();
            (e0, e1)
        });
        assert_eq!(
            exit0.expect("vcpu 0 run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(
            exit1.expect("vcpu 1 run"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 1,
                write: true,
                data: [0x22, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("drain initial dirty pages".into());
        let mut initial = Vec::new();
        machine
            .take_dirty(&mut initial)
            .expect("initial take_dirty");
        let expected: BTreeSet<DirtyPage> = [2, 3]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&initial, &expected);

        note("settle every vcpu, flush_to_guest_ram, verify no new dirty pages".into());
        for vcpu in &machine.vcpus {
            assert_eq!(vcpu.settle(), Ok(None));
        }
        Arm64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut after_flush = Vec::new();
        machine
            .take_dirty(&mut after_flush)
            .expect("take_dirty after flush");
        assert!(
            after_flush.is_empty(),
            "settle + flush_to_guest_ram must not add dirty pages, got {after_flush:?}"
        );

        note("save machine and verify no new dirty pages".into());
        let mut state = Vec::new();
        Arm64::save(&machine, &mut state).expect("Arm64::save");
        assert!(!state.is_empty());

        let mut after_save = Vec::new();
        machine
            .take_dirty(&mut after_save)
            .expect("take_dirty after save");
        assert!(
            after_save.is_empty(),
            "Arm64::save must not add dirty pages, got {after_save:?}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_dirty_mmio_store_exit_does_not_hide_ram_write() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        note("build".into());
        let page = dirty_page_size();
        let page_u64 = page as u64;
        let Some((host, region, ram, machine)) = try_build_with_ram_bytes(&kvm, 1, 4 * page) else {
            return;
        };

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_ram_then_mmio_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            param_off,
            &[RAM_GPA + 2 * page_u64, RAM_GPA + 3 * page_u64, MMIO_A],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("pair 1: parked on MMIO store exit, take_dirty before and after settle".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run pair 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut before_settle = Vec::new();
        machine
            .take_dirty(&mut before_settle)
            .expect("take_dirty before settle");
        let expected: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 2 }].into();
        assert_dirty_set(&before_settle, &expected);

        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        let mut after_settle = Vec::new();
        machine
            .take_dirty(&mut after_settle)
            .expect("take_dirty after settle");
        assert!(
            after_settle.is_empty(),
            "expected no duplicate dirty page after settle, got {after_settle:?}"
        );
        let pair1_count = before_settle
            .iter()
            .chain(&after_settle)
            .filter(|&&d| d == DirtyPage { slot: 0, page: 2 })
            .count();
        assert_eq!(pair1_count, 1);

        note("pair 2: settle first, then take_dirty sees the RAM write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run pair 2"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [0x22, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        let mut after_settle_only = Vec::new();
        machine
            .take_dirty(&mut after_settle_only)
            .expect("take_dirty after settle pair 2");
        assert_eq!(after_settle_only, vec![DirtyPage { slot: 0, page: 3 }]);

        let mut drained = Vec::new();
        machine
            .take_dirty(&mut drained)
            .expect("take_dirty drained");
        assert!(drained.is_empty());

        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        let mut b2 = [0u8; 1];
        let mut b3 = [0u8; 1];
        ram.read(2 * page_u64, &mut b2).expect("read page 2");
        ram.read(3 * page_u64, &mut b3).expect("read page 3");
        assert_eq!(b2, [0x11]);
        assert_eq!(b3, [0x22]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

struct SmapsVma {
    start: u64,
    end: u64,
    kernel_page_size_kb: Option<u64>,
    shared_hugetlb_kb: Option<u64>,
    private_hugetlb_kb: Option<u64>,
    vm_flags: String,
}

fn find_smaps_vmas_by_memfd_name(memfd_name: &str) -> Result<Vec<SmapsVma>, std::io::Error> {
    let smaps = std::fs::read_to_string("/proc/self/smaps")?;
    let expected_path = format!("/memfd:{memfd_name}");
    let mut matches = Vec::new();
    let mut current: Option<SmapsVma> = None;

    for line in smaps.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if let Some((start_hex, end_hex)) = first.split_once('-')
            && let (Ok(start), Ok(end)) = (
                u64::from_str_radix(start_hex, 16),
                u64::from_str_radix(end_hex, 16),
            )
        {
            if let Some(prev) = current.take() {
                matches.push(prev);
            }
            if parts.nth(4) == Some(expected_path.as_str()) {
                current = Some(SmapsVma {
                    start,
                    end,
                    kernel_page_size_kb: None,
                    shared_hugetlb_kb: None,
                    private_hugetlb_kb: None,
                    vm_flags: String::new(),
                });
            }
            continue;
        }
        let Some(vma) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("KernelPageSize:") {
            if let Some(num) = rest.split_whitespace().next() {
                vma.kernel_page_size_kb = num.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("Shared_Hugetlb:") {
            if let Some(num) = rest.split_whitespace().next() {
                vma.shared_hugetlb_kb = num.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("Private_Hugetlb:") {
            if let Some(num) = rest.split_whitespace().next() {
                vma.private_hugetlb_kb = num.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("VmFlags:") {
            vma.vm_flags = rest.trim().to_string();
        }
    }
    if let Some(prev) = current.take() {
        matches.push(prev);
    }
    Ok(matches)
}

const HUGE_TWO_MIB: usize = 2 * 1024 * 1024;
const HUGE_BLOCKS: usize = 3;
const HUGE_TOTAL_LEN: usize = HUGE_BLOCKS * HUGE_TWO_MIB;

static HUGE_MEMFD_SEQ: AtomicU64 = AtomicU64::new(0);

struct HugeDirtyMachine {
    machine: Machine<Arm64>,
    ram: GuestRam,
    _memfd: File,
    page_u64: u64,
    pages_per_block: u64,
}

fn try_setup_huge_dirty_machine(
    kvm: &Kvm,
    test_name: &str,
    note: &dyn Fn(String),
) -> Option<HugeDirtyMachine> {
    let page = dirty_page_size();
    if page != 4096 {
        eprintln!(
            "skipping arm64 huge-page dirty test: 2 MiB PMD blocks require 4 KiB host pages (got {page})"
        );
        return None;
    }
    let page_u64 = page as u64;
    let pages_per_block = (HUGE_TWO_MIB / page) as u64;

    note("allocate 2 MiB hugetlb memfd".into());
    let seq = HUGE_MEMFD_SEQ.fetch_add(1, Ordering::Relaxed);
    let memfd_name = format!("rvisor-huge-dirty-{}-{seq}", std::process::id());
    let memfd_c_name = format!("{memfd_name}\0");
    // SAFETY: `memfd_c_name` is NUL-terminated for the duration of `memfd_create(2)`.
    let raw_fd = unsafe {
        syscall(
            SYS_MEMFD_CREATE,
            memfd_c_name.as_ptr(),
            MFD_CLOEXEC | MFD_HUGETLB | MFD_HUGE_2MB,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        eprintln!(
            "skipping arm64 huge-page dirty test: memfd_create(MFD_HUGETLB | MFD_HUGE_2MB) failed: {err}"
        );
        return None;
    }
    // SAFETY: `memfd_create` succeeded and returned a fresh owned file descriptor.
    let memfd = File::from(unsafe { OwnedFd::from_raw_fd(raw_fd as c_int) });
    if let Err(err) = memfd.set_len(HUGE_TOTAL_LEN as u64) {
        eprintln!(
            "skipping arm64 huge-page dirty test: ftruncate({HUGE_TOTAL_LEN}) on 2 MiB hugetlb memfd failed: {err}"
        );
        return None;
    }

    let registry = BackingRegistry::new();
    let region_id = RegionId(BackingRegistry::next_id());
    registry.register(
        region_id,
        BackingEntry {
            fd: memfd.as_raw_fd(),
            fd_offset: 0,
            base: 0,
            len: HUGE_TOTAL_LEN,
            kind: RegionKind::SharedMemfd,
        },
    );
    let ram = match GuestRam::map(&registry, region_id) {
        Ok(ram) => ram,
        Err(PlatformError::OutOfMemory) => {
            eprintln!(
                "skipping arm64 huge-page dirty test: no 2 MiB huge pages available (GuestRam::map returned OutOfMemory)"
            );
            return None;
        }
        Err(err) => panic!("unexpected GuestRam::map error on 2 MiB hugetlb memfd: {err:?}"),
    };
    registry.unregister(region_id);

    // Fault one byte per 2 MiB block so hugetlb pages are allocated before checking smaps.
    let mut probe = [0u8; 1];
    for blk in 0..HUGE_BLOCKS {
        ram.read((blk * HUGE_TWO_MIB) as u64, &mut probe)
            .expect("ram.read huge block");
    }

    note("verify 2 MiB hugetlb mapping in /proc/self/smaps".into());
    let vmas = find_smaps_vmas_by_memfd_name(&memfd_name).expect("read /proc/self/smaps");
    assert_eq!(
        vmas.len(),
        1,
        "expected exactly one VMA for /memfd:{memfd_name}, found {}",
        vmas.len()
    );
    let vma = &vmas[0];
    let resident_hugetlb_kb =
        vma.shared_hugetlb_kb.unwrap_or(0) + vma.private_hugetlb_kb.unwrap_or(0);
    eprintln!(
        "{test_name}: smaps VMA {:#x}..{:#x}, KernelPageSize={:?} kB, Shared_Hugetlb={:?} kB, Private_Hugetlb={:?} kB, VmFlags={}",
        vma.start,
        vma.end,
        vma.kernel_page_size_kb,
        vma.shared_hugetlb_kb,
        vma.private_hugetlb_kb,
        vma.vm_flags
    );
    assert!(
        vma.start.is_multiple_of(HUGE_TWO_MIB as u64)
            && RAM_GPA.is_multiple_of(HUGE_TWO_MIB as u64),
        "HVA ({:#x}) and GPA ({:#x}) must be 2 MiB aligned for Stage-2 block mapping",
        vma.start,
        RAM_GPA
    );
    assert_eq!(vma.end - vma.start, HUGE_TOTAL_LEN as u64);
    assert_eq!(
        vma.kernel_page_size_kb,
        Some(2048),
        "mapping is not backed by 2 MiB huge pages"
    );
    assert_eq!(
        resident_hugetlb_kb,
        (HUGE_TOTAL_LEN / 1024) as u64,
        "expected all {HUGE_BLOCKS} 2 MiB hugetlb pages resident"
    );
    assert!(
        vma.vm_flags.split_whitespace().any(|f| f == "ht"),
        "VMA missing VM_HUGETLB flag (ht): {}",
        vma.vm_flags
    );

    note("build machine and map huge-page GuestRam".into());
    let machine = try_build_machine(kvm, 1)?;
    machine
        .vm
        .set_ram(0, RAM_GPA, &ram, false)
        .expect("vm.set_ram huge ram");

    Some(HugeDirtyMachine {
        machine,
        ram,
        _memfd: memfd,
        page_u64,
        pages_per_block,
    })
}

#[test]
fn machine_arm64_dirty_huge_pages_report_base_pages() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        let Some(setup) = try_setup_huge_dirty_machine(
            &kvm,
            "machine_arm64_dirty_huge_pages_report_base_pages",
            note,
        ) else {
            return;
        };
        let HugeDirtyMachine {
            machine,
            ram,
            _memfd,
            page_u64,
            pages_per_block,
        } = setup;

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram.write(0, code).expect("ram.write code");

        let blk1_p0 = pages_per_block + 1;
        let blk1_p1 = pages_per_block + 20;
        let blk2_p0 = 2 * pages_per_block + 7;
        write_u64s(
            &ram,
            param_off,
            &[
                3,
                MMIO_A,
                RAM_GPA + blk1_p0 * page_u64,
                0x11,
                RAM_GPA + blk1_p1 * page_u64,
                0x22,
                RAM_GPA + blk2_p0 * page_u64,
                0x33,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        eprintln!("machine_arm64_dirty_huge_pages_report_base_pages: reported = {dirty:?}");
        let expected: BTreeSet<DirtyPage> = [blk1_p0, blk1_p1, blk2_p0]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected);

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        let mut byte = [0u8; 1];
        for (p, want) in [
            (blk1_p0, 0x11),
            (blk1_p1, 0x22),
            (blk2_p0, 0x33),
            (pages_per_block, 0x00),
        ] {
            ram.read(p * page_u64, &mut byte).expect("ram.read");
            assert_eq!(byte, [want]);
        }

        drop(machine);
        drop(ram);
        drop(_memfd);
    });
}

#[test]
fn machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        let Some(setup) = try_setup_huge_dirty_machine(
            &kvm,
            "machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages",
            note,
        ) else {
            return;
        };
        let HugeDirtyMachine {
            machine,
            ram,
            _memfd,
            page_u64,
            pages_per_block,
        } = setup;

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_rounds_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_rounds_end,
        );
        ram.write(0, code).expect("ram.write code");

        let blk1_pre = pages_per_block + 3;
        let blk2_pre = 2 * pages_per_block + 5;
        let blk1_p0 = pages_per_block + 1;
        let blk1_p1 = pages_per_block + 20;
        let blk2_p0 = 2 * pages_per_block + 7;
        let blk2_p1 = 2 * pages_per_block + 19;
        write_u64s(
            &ram,
            param_off,
            &[
                MMIO_A,
                // Phase 1 (tracking off): map blocks 1 and 2 writable at stage 2.
                2,
                RAM_GPA + blk1_pre * page_u64,
                0xa1,
                RAM_GPA + blk2_pre * page_u64,
                0xa2,
                // Phase 2 (tracking on): permission faults on existing block mappings.
                3,
                RAM_GPA + blk1_p0 * page_u64,
                0x11,
                RAM_GPA + blk1_p1 * page_u64,
                0x22,
                RAM_GPA + blk2_p0 * page_u64,
                0x33,
                // Phase 3 (tracking on, after empty take): one more base page.
                1,
                RAM_GPA + blk2_p1 * page_u64,
                0x44,
                0,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("phase 1: map huge blocks writable before dirty tracking".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run phase 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("start dirty tracking and run phase 2".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run phase 2"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [2, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty phase 2");
        eprintln!(
            "machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages: phase 2 reported = {dirty:?}"
        );
        let expected_phase2: BTreeSet<DirtyPage> = [blk1_p0, blk1_p1, blk2_p0]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected_phase2);

        let mut dirty2 = Vec::new();
        machine
            .take_dirty(&mut dirty2)
            .expect("take_dirty phase 2 drain");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        note("phase 3: write one more page and verify".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run phase 3"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [3, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty3 = Vec::new();
        machine.take_dirty(&mut dirty3).expect("take_dirty phase 3");
        eprintln!(
            "machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages: phase 3 reported = {dirty3:?}"
        );
        let expected_phase3: BTreeSet<DirtyPage> = [DirtyPage {
            slot: 0,
            page: blk2_p1,
        }]
        .into_iter()
        .collect();
        assert_dirty_set(&dirty3, &expected_phase3);

        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        let mut byte = [0u8; 1];
        for (p, want) in [
            (blk1_pre, 0xa1),
            (blk2_pre, 0xa2),
            (blk1_p0, 0x11),
            (blk1_p1, 0x22),
            (blk2_p0, 0x33),
            (blk2_p1, 0x44),
            (pages_per_block, 0x00),
            (2 * pages_per_block, 0x00),
        ] {
            ram.read(p * page_u64, &mut byte).expect("ram.read");
            assert_eq!(byte, [want]);
        }

        drop(machine);
        drop(ram);
        drop(_memfd);
    });
}

static MISSING_TMP_SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = MISSING_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn try_watch_missing<F>(ram: &GuestRam, ranges: &[(u64, u64)], on_fault: F) -> Option<MissingWatch>
where
    F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
{
    match ram.watch_missing(ranges, on_fault) {
        Ok(w) => Some(w),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping userfaultfd test: kernel-mode userfaultfd unavailable");
            None
        }
        Err(e) => panic!("unexpected watch_missing error: {e:?}"),
    }
}

fn try_build_over_reserved_ram(
    kvm: &Kvm,
    vcpu_count: usize,
    ram: &GuestRam,
) -> Option<Machine<Arm64>> {
    let machine = try_build_machine(kvm, vcpu_count)?;
    machine
        .vm
        .set_ram(0, RAM_GPA, ram, false)
        .expect("vm.set_ram");
    Some(machine)
}

fn mmio_byte_write(addr: u64, byte: u8) -> VmExit {
    let mut data = [0u8; 8];
    data[0] = byte;
    VmExit::Mmio {
        addr,
        len: 1,
        write: true,
        data,
    }
}

fn load_missing_read_one(ram: &GuestRam) {
    let code = asm_bytes(
        &raw const __rvisor_kvm_machine_arm64_missing_read_one_start,
        &raw const __rvisor_kvm_machine_arm64_missing_read_one_end,
    );
    ram.write(0, code).expect("ram.write code");
}

#[test]
fn machine_arm64_missing_guest_read_and_write_fill_and_map_piece_dirty_tracking() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("setup backing file and reserved GuestRam".into());
        let ps = dirty_page_size();
        let psu = ps as u64;
        let tmp = TempDir::new("kvm-arm64-missing-rw-dirty");
        let img_path = tmp.path().join("missing.img");
        let mut original = vec![0u8; 2 * ps];
        original[..ps].fill(0x61);
        original[ps..].fill(0x62);
        fs::write(&img_path, &original).expect("write image");
        let file = Arc::new(File::open(&img_path).expect("open image"));

        let ram = Arc::new(GuestRam::reserve(16 * psu).expect("reserve"));
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_missing_rw_start,
            &raw const __rvisor_kvm_machine_arm64_missing_rw_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            psu,
            &[
                RAM_GPA + 4 * psu,
                RAM_GPA + 5 * psu,
                RAM_GPA + 6 * psu,
                RAM_GPA + 7 * psu,
                MMIO_A,
                MMIO_B,
            ],
        );

        let fault_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let fault_offsets_cb = Arc::clone(&fault_offsets);
        let ram_cb = Arc::clone(&ram);
        let file_cb = Arc::clone(&file);
        let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 4 * psu)], move |off, len| {
            assert_eq!(len, psu);
            fault_offsets_cb.lock().unwrap().push(off);
            match off / psu {
                4 => ram_cb.fill(off, &vec![0x41u8; ps]),
                5 => ram_cb.fill(off, &vec![0x42u8; ps]),
                6 => ram_cb.map_piece(off, file_cb.as_fd(), 0, psu),
                7 => ram_cb.map_piece(off, file_cb.as_fd(), psu, psu),
                _ => panic!("unexpected fault offset outside declared range: {off:#x}"),
            }
        }) else {
            return;
        };

        let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
            return;
        };
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + psu,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run read fill"),
            mmio_byte_write(MMIO_A, 0x41)
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run read map_piece"),
            mmio_byte_write(MMIO_A + 1, 0x61)
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run done"),
            mmio_byte_write(MMIO_B, 1)
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let expected: BTreeSet<DirtyPage> = [5u64, 7]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        assert_dirty_set(&dirty, &expected);

        let mut check = [0u8; 2];
        ram.read(4 * psu, &mut check).expect("read page 4");
        assert_eq!(check, [0x41, 0x41]);
        ram.read(5 * psu, &mut check).expect("read page 5");
        assert_eq!(check, [0xaa, 0x42]);
        ram.read(6 * psu, &mut check).expect("read page 6");
        assert_eq!(check, [0x61, 0x61]);
        ram.read(7 * psu, &mut check).expect("read page 7");
        assert_eq!(check, [0xbb, 0x62]);

        let mut seen = fault_offsets.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, [4 * psu, 5 * psu, 6 * psu, 7 * psu]);

        watch.stop().expect("watch stop");
        drop(machine);
        drop(ram);
        drop(file);
        assert_eq!(
            fs::read(&img_path).expect("read backing file"),
            original,
            "backing file must remain unmodified"
        );
    });
}

#[test]
fn machine_arm64_missing_two_vcpus_fault_one_range_single_supply() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(120), move |note| {
        let ps = dirty_page_size();
        let psu = ps as u64;
        for use_map_piece in [false, true] {
            note(format!(
                "start 2-vcpu missing test map_piece={use_map_piece}"
            ));
            let tmp = TempDir::new("kvm-arm64-missing-2vcpu");
            let img_path = tmp.path().join("unit.img");
            let mut unit = vec![0u8; 2 * ps];
            unit[..ps].fill(0x73);
            unit[ps..].fill(0x74);
            fs::write(&img_path, &unit).expect("write unit");
            let file = Arc::new(File::open(&img_path).expect("open unit"));

            let ram = Arc::new(GuestRam::reserve(16 * psu).expect("reserve"));
            let Some(machine) = try_build_over_reserved_ram(&kvm, 2, &ram) else {
                return;
            };
            let vcpu1_mpidr = Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)");

            let boot_code = asm_bytes(
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_start,
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_end,
            );
            let secondary_code = asm_bytes(
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_start,
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_end,
            );
            let secondary_off = psu;
            let boot_param_off = 2 * psu;
            let secondary_param_off = 2 * psu + 0x100;
            let ready_gpa = RAM_GPA + 3 * psu;
            let go_gpa = RAM_GPA + 3 * psu + 8;
            ram.write(0, boot_code).expect("ram.write boot");
            ram.write(secondary_off, secondary_code)
                .expect("ram.write secondary");
            ram.write(3 * psu, &[0u8; 16]).expect("zero sync area");
            write_u64s(
                &ram,
                boot_param_off,
                &[
                    vcpu1_mpidr,
                    RAM_GPA + secondary_off,
                    RAM_GPA + secondary_param_off,
                    ready_gpa,
                    go_gpa,
                    RAM_GPA + 4 * psu,
                    MMIO_A,
                ],
            );
            write_u64s(
                &ram,
                secondary_param_off,
                &[ready_gpa, go_gpa, RAM_GPA + 5 * psu, MMIO_B],
            );
            Arm64::set_boot_state(
                &machine,
                &Arm64BootState {
                    pc: RAM_GPA,
                    x0: RAM_GPA + boot_param_off,
                },
            )
            .expect("set_boot_state");

            let supply_calls = Arc::new(AtomicU32::new(0));
            let supply_calls_cb = Arc::clone(&supply_calls);
            let ram_cb = Arc::clone(&ram);
            let file_cb = Arc::clone(&file);
            let unit_cb = unit.clone();
            let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 2 * psu)], move |_off, _len| {
                std::thread::sleep(Duration::from_millis(10));
                supply_calls_cb.fetch_add(1, Ordering::SeqCst);
                if use_map_piece {
                    ram_cb.map_piece(4 * psu, file_cb.as_fd(), 0, 2 * psu)
                } else {
                    ram_cb.fill(4 * psu, &unit_cb)
                }
            }) else {
                return;
            };

            let failed = AtomicBool::new(false);
            let run_until_report = |idx: usize, report_addr: u64| -> u8 {
                loop {
                    match machine.vcpus[idx]
                        .run()
                        .unwrap_or_else(|e| panic!("run vcpu {idx}: {e:?}"))
                    {
                        VmExit::Mmio {
                            addr,
                            len: 1,
                            write: true,
                            data,
                        } if addr == report_addr => return data[0],
                        VmExit::Interrupted if failed.load(Ordering::SeqCst) => {
                            panic!("vcpu {idx} stopped because the other one failed")
                        }
                        VmExit::Interrupted => continue,
                        other => {
                            failed.store(true, Ordering::SeqCst);
                            machine.vcpus[1 - idx].kicker().kick();
                            panic!("unexpected vcpu {idx} exit: {other:?}")
                        }
                    }
                }
            };
            let (out0, out1) = std::thread::scope(|s| {
                let _g0 = KickOnDrop::new(machine.vcpus[0].kicker());
                let _g1 = KickOnDrop::new(machine.vcpus[1].kicker());
                let t0 = s.spawn(|| run_until_report(0, MMIO_A));
                let t1 = s.spawn(|| run_until_report(1, MMIO_B));
                (t0.join().expect("join 0"), t1.join().expect("join 1"))
            });

            assert_eq!(out0, 0x73);
            assert_eq!(out1, 0x74);
            assert_eq!(supply_calls.load(Ordering::SeqCst), 1);
            watch.stop().expect("watch stop");
        }
    });
}

#[test]
fn machine_arm64_missing_failing_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        let psu = dirty_page_size() as u64;
        for (label, cb_err, expected_err) in [
            (
                "explicit error",
                Err(PlatformError::Backend(5)),
                PlatformError::Backend(5),
            ),
            ("ok without supply", Ok(()), PlatformError::InvalidArgument),
        ] {
            note(format!("failing resolver case: {label}"));
            let ram = GuestRam::reserve(8 * psu).expect("reserve");
            load_missing_read_one(&ram);

            let Some(watch) = try_watch_missing(&ram, &[(4 * psu, psu)], move |_, _| cb_err) else {
                return;
            };
            let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
                return;
            };
            Arm64::set_boot_state(
                &machine,
                &Arm64BootState {
                    pc: RAM_GPA,
                    x0: RAM_GPA + 4 * psu,
                },
            )
            .expect("set_boot_state");

            // KVM_RUN must unblock with EFAULT (14) without reaching the MMIO report.
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
            assert_eq!(watch.error(), Some(expected_err));
            assert_eq!(watch.stop(), Err(expected_err));
            // Even after the watch is gone, the failed page stays inaccessible (never zero bytes).
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        }
    });
}

#[test]
fn machine_arm64_missing_panicking_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        let ps = dirty_page_size();
        let psu = ps as u64;
        let ram = GuestRam::reserve(8 * psu).expect("reserve");
        load_missing_read_one(&ram);

        let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 2 * psu)], move |_, _| {
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };
        let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
            return;
        };
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + 4 * psu,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page".into());
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        assert_eq!(watch.error(), Some(PlatformError::Backend(5)));
        // The watch ended with its thread: the page nobody touched cannot be supplied any more.
        assert_eq!(
            ram.fill(5 * psu, &vec![0u8; ps]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
    });
}

#[test]
fn machine_arm64_missing_resolver_panicking_during_stop_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        let psu = dirty_page_size() as u64;
        let ram = GuestRam::reserve(8 * psu).expect("reserve");
        load_missing_read_one(&ram);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (stopping_tx, stopping_rx) = mpsc::channel::<()>();
        let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 2 * psu)], move |_, _| {
            let _ = entered_tx.send(());
            let _ = stopping_rx.recv_timeout(Duration::from_secs(20));
            // `stop` sets its flag before it joins this thread; give it time to get there.
            std::thread::sleep(Duration::from_millis(300));
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };
        let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
            return;
        };
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + 4 * psu,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page, then stop while the resolver is running".into());
        std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            entered_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("the resolver was called");
            stopping_tx.send(()).expect("the resolver is waiting");
            assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Err(PlatformError::Backend(14))
            );
        });
    });
}
