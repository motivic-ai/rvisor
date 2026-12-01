//! Integration tests for Linux arm64 KVM [`Machine`] / [`MachineArch`].
//!
//! On hosts without `/dev/kvm` or arm64 KVM GICv3/PSCI support, each KVM test
//! skips cleanly with a printed reason.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use core::arch::global_asm;
use core::ffi::c_int;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{
    BackingRegistry, GuestRam, Kvm, LinuxHost, Machine, MachineArch, SystemEvent, VmExit,
};

const RAM_GPA: u64 = 0x4000_0000;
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

const DEFAULT_VM_CFG: Arm64VmConfig = Arm64VmConfig {
    ipa_bits: IPA_BITS,
    gic_dist_addr: GIC_DIST_GPA,
    gic_redist_addr: GIC_REDIST_GPA,
};

unsafe extern "C" {
    fn eventfd(initval: u32, flags: c_int) -> c_int;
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

fn try_build_with_ram(
    kvm: &Kvm,
    vcpu_count: usize,
) -> Option<(
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<Arm64>,
)> {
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

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(RAM_LEN).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    machine
        .vm
        .set_ram(0, RAM_GPA, &ram, false)
        .expect("vm.set_ram");
    Some((host, region, ram, machine))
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
