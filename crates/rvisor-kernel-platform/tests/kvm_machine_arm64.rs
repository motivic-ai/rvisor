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
