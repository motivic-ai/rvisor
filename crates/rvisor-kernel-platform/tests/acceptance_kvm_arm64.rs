//! Acceptance tests for minimal Linux arm64 `/dev/kvm` VM and vCPU mechanics.
//!
//! Each test skips cleanly when `/dev/kvm` is unavailable (`PlatformError::Unsupported`).
//!
//! No arm64 host with `/dev/kvm` exists in the fleet yet, so these run under emulated EL2:
//! `bash crates/rvisor-kernel-platform/tests/arm64_el2.sh` on an x86-64 Linux host. First passed
//! there on 2026-12-01 under QEMU 9.1.2 TCG (`-machine virt,virtualization=on,gic-version=3
//! -cpu max -smp 2`) with an Alpine `linux-virt` 6.12.115 arm64 guest kernel. That shows
//! behaviour only; nothing timed there is a benchmark number.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use core::arch::global_asm;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::arm64::{CoreReg, VcpuExit, Vm};

/// Guest-physical base for RAM (aligned to 4 KiB, 16 KiB, and 64 KiB host pages).
const RAM_GPA: u64 = 0x4000_0000;
/// RAM size that is a multiple of 4 KiB, 16 KiB, and 64 KiB host page sizes.
const RAM_LEN: usize = 64 * 1024;
/// Unmapped guest-physical address used to trigger a stage-2 MMIO exit.
const MMIO_GPA: u64 = 0x0900_0000;

// Position-independent AArch64 EL1 guest snippet:
//   x0 = operand A, x1 = operand B, x2 = unmapped MMIO address.
//   1. Computes `(w0 + w1) as u8` and writes it as a 1-byte store to `[x2]` -> MMIO exit.
//   2. Invokes PSCI 0.2 SYSTEM_OFF (`0x8400_0008`) via `hvc #0` -> Shutdown exit.
global_asm!(
    ".pushsection .text.rvisor_kvm_arm64_accept_guest, \"ax\", @progbits",
    ".balign 4",
    ".globl __rvisor_kvm_arm64_accept_guest_start",
    ".hidden __rvisor_kvm_arm64_accept_guest_start",
    ".globl __rvisor_kvm_arm64_accept_guest_end",
    ".hidden __rvisor_kvm_arm64_accept_guest_end",
    "__rvisor_kvm_arm64_accept_guest_start:",
    "add w3, w0, w1",
    "strb w3, [x2]",
    "movz w0, #0x0008",
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    "b .",
    "__rvisor_kvm_arm64_accept_guest_end:",
    ".popsection",
);

unsafe extern "C" {
    static __rvisor_kvm_arm64_accept_guest_start: u8;
    static __rvisor_kvm_arm64_accept_guest_end: u8;
}

fn guest_code_bytes() -> &'static [u8] {
    let start = &raw const __rvisor_kvm_arm64_accept_guest_start;
    let end = &raw const __rvisor_kvm_arm64_accept_guest_end;
    let len = (end as usize)
        .checked_sub(start as usize)
        .expect("guest code labels out of order");
    assert!(len >= 20 && len.is_multiple_of(4));
    // SAFETY: `start..end` spans the static immutable bytes emitted by `global_asm!`.
    unsafe { core::slice::from_raw_parts(start, len) }
}

fn try_vm() -> Option<Vm> {
    match Vm::new() {
        Ok(vm) => Some(vm),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected Vm::new() error: {e:?}"),
    }
}

#[test]
fn vcpu_runs_guest_code_to_an_mmio_write() {
    let Some(mut vm) = try_vm() else {
        return;
    };

    let code = guest_code_bytes();
    let mut ram = vm.add_ram(RAM_GPA, RAM_LEN).expect("add_ram");
    ram.write(0, code);

    let mut readback = vec![0u8; code.len()];
    ram.read(0, &mut readback);
    assert_eq!(readback, code);

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    let a: u64 = 0x19;
    let b: u64 = 0x28;
    vcpu.set_core_reg(CoreReg::X(0), a).expect("set x0");
    vcpu.set_core_reg(CoreReg::X(1), b).expect("set x1");
    vcpu.set_core_reg(CoreReg::X(2), MMIO_GPA).expect("set x2");
    vcpu.set_core_reg(CoreReg::Pc, RAM_GPA).expect("set pc");

    let exit = vcpu.run().expect("vcpu.run");
    match exit {
        VcpuExit::Mmio {
            addr,
            data,
            len,
            write,
        } => {
            assert_eq!(addr, MMIO_GPA);
            assert_eq!(len, 1);
            assert!(write);
            assert_eq!(data[0], (a + b) as u8);
        }
        other => panic!("expected MMIO write exit, got {other:?}"),
    }
}

#[test]
fn guest_psci_system_off_exits_as_shutdown() {
    let Some(mut vm) = try_vm() else {
        return;
    };

    let code = guest_code_bytes();
    let mut ram = vm.add_ram(RAM_GPA, RAM_LEN).expect("add_ram");
    ram.write(0, code);

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    vcpu.set_core_reg(CoreReg::X(0), 0x05).expect("set x0");
    vcpu.set_core_reg(CoreReg::X(1), 0x07).expect("set x1");
    vcpu.set_core_reg(CoreReg::X(2), MMIO_GPA).expect("set x2");
    vcpu.set_core_reg(CoreReg::Pc, RAM_GPA).expect("set pc");

    let first = vcpu.run().expect("first vcpu.run");
    assert!(
        matches!(
            first,
            VcpuExit::Mmio {
                addr: MMIO_GPA,
                len: 1,
                write: true,
                ..
            }
        ),
        "expected initial MMIO write exit, got {first:?}"
    );

    let pc = vcpu.core_reg(CoreReg::Pc).expect("read pc");
    assert!(
        (RAM_GPA..RAM_GPA + code.len() as u64).contains(&pc),
        "expected PC {pc:#x} inside loaded code {RAM_GPA:#x}..{:#x}",
        RAM_GPA + code.len() as u64
    );

    let second = vcpu.run().expect("second vcpu.run");
    assert_eq!(second, VcpuExit::Shutdown);
}

#[test]
fn add_ram_rejects_unaligned_ranges() {
    let Some(mut vm) = try_vm() else {
        return;
    };

    assert_eq!(
        vm.add_ram(RAM_GPA + 1, RAM_LEN).err(),
        Some(PlatformError::InvalidArgument)
    );
    assert_eq!(
        vm.add_ram(RAM_GPA + 0x800, RAM_LEN).err(),
        Some(PlatformError::InvalidArgument)
    );
    assert_eq!(
        vm.add_ram(RAM_GPA, RAM_LEN + 1).err(),
        Some(PlatformError::InvalidArgument)
    );
    assert_eq!(
        vm.add_ram(RAM_GPA, 0x800).err(),
        Some(PlatformError::InvalidArgument)
    );
    assert_eq!(
        vm.add_ram(RAM_GPA, 0).err(),
        Some(PlatformError::InvalidArgument)
    );
}
