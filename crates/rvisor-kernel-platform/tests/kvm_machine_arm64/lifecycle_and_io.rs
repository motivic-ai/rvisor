use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{
    BackingRegistry, GuestRam, LinuxHost, MachineArch, SystemEvent, VmExit,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::asm_guests::*;
use crate::helpers::*;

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
                cpu_tag: None,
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
                cpu_tag: None,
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

#[test]
fn machine_arm64_probe_and_build_with_cpu_tags() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let tags = match Arm64::probe_cpu_tags(&kvm) {
        Ok(tags) => tags,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM cpu_tag test: host KVM lacks PSCI/IPA support");
            return;
        }
        Err(e) => panic!("unexpected Arm64::probe_cpu_tags() error: {e:?}"),
    };
    for &tag in &tags {
        let cfg = Arm64VmConfig {
            cpu_tag: Some(tag),
            ..DEFAULT_VM_CFG
        };
        let machine = Arm64::build(&kvm, &cfg, &[Arm64VcpuConfig])
            .unwrap_or_else(|e| panic!("advertised cpu_tag {tag:?} must build cleanly: {e:?}"));
        assert_eq!(machine.config.0.cpu_tag, Some(tag));
        let mut encoded = Vec::new();
        Arm64::encode_config(&machine.config.0, &machine.config.1, &mut encoded);
        let (decoded_vm, _) = Arm64::decode_config(&encoded).expect("decode_config");
        assert_eq!(decoded_vm.cpu_tag, Some(tag));
    }
}
