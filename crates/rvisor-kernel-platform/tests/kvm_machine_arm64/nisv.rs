use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState};
use rvisor_kernel_platform::{GuestRam, MachineArch, SystemEvent, VmExit};
use std::time::{Duration, Instant};

use crate::asm_guests::*;
use crate::helpers::*;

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
