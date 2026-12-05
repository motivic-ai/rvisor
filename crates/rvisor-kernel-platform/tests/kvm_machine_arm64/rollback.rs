//! Live Linux arm64 `/dev/kvm` integration tests for Wave 4 in-place rollback (`#3163`).
//!
//! Skips cleanly on hosts without `/dev/kvm` or arm64 KVM GICv3/PSCI support.

use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState};
use rvisor_kernel_platform::kvm::machine::{MachineMismatch, MachineRestoreError};
use rvisor_kernel_platform::{GuestRam, Machine, MachineArch, SystemEvent, VmExit};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use crate::asm_guests::*;
use crate::helpers::*;

fn rollback_in_place(machine: &Machine<Arm64>, state: &[u8]) -> Result<(), PlatformError> {
    Arm64::prepare_rollback(machine, Arm64::machine_view(machine), state).map_err(
        |err| match err {
            MachineRestoreError::Platform(e) => e,
            MachineRestoreError::Mismatch(_) => PlatformError::InvalidArgument,
        },
    )?;
    Arm64::restore_state_in_place(machine, state)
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

#[test]
fn machine_arm64_rollback_replays_gprs_and_sysreg_in_place() {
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

        note("run to checkpoint and save".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run checkpoint"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0; 8],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let view = Arm64::machine_view(&machine).to_vec();
        let (_, state) = save_machine(&machine);

        // Run the live machine all the way to shutdown, then roll back in place twice.
        for round in 0..3 {
            note(format!("round {round}: verify 29 registers + shutdown"));
            for (i, &want) in expected.iter().enumerate() {
                let exit = machine.vcpus[0].run().expect("run report");
                assert_eq!(
                    exit,
                    VmExit::Mmio {
                        addr: MMIO_A + (i as u64) * 8,
                        len: 8,
                        write: true,
                        data: want.to_le_bytes(),
                    },
                    "round {round} mismatch at register slot {i}"
                );
            }
            assert_eq!(
                machine.vcpus[0].run().expect("run shutdown"),
                VmExit::SystemEvent(SystemEvent::Shutdown)
            );
            assert_eq!(machine.vcpus[0].settle(), Ok(None));

            if round < 2 {
                note(format!(
                    "round {round}: prepare_rollback + restore_state_in_place"
                ));
                assert_eq!(Arm64::prepare_rollback(&machine, &view, &state), Ok(()));
                Arm64::restore_state_in_place(&machine, &state)
                    .expect("Arm64::restore_state_in_place");
            }
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_rollback_clears_post_snapshot_spi_and_preserves_irqfd() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build and bind irqfd".into());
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

        note("save S0 before pulsing irqfd".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run configured"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (_, state_before_pulse) = save_machine(&machine);

        note("pulse irqfd, reach MMIO_B=2, save S1".into());
        let mut trigger_file = File::from(trigger);
        trigger_file
            .write_all(&1u64.to_ne_bytes())
            .expect("write irqfd 1");
        assert_eq!(
            machine.vcpus[0].run().expect("run after pulse 1"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [2, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (_, state_with_pending_spi) = save_machine(&machine);

        note(
            "rollback directly from live pending S1 to clean S0 (W1C must clear undelivered SPI)"
                .into(),
        );
        rollback_in_place(&machine, &state_before_pulse).expect("rollback live S1 -> S0");
        assert_eq!(
            machine.vcpus[0]
                .run()
                .expect("run to MMIO_B=2 without pulse"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [2, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        // Guest now unmasks IRQs and blocks in wfi; if W1C failed to clear the undelivered
        // SPI from S1, this run would immediately trap to MMIO_A (INTID 32) instead of blocking.
        let kicker = machine.vcpus[0].kicker();
        let wfi_exit = std::thread::scope(|s| {
            let vcpu = s.spawn(|| machine.vcpus[0].run());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !machine.vcpus[0].is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            let running = machine.vcpus[0].is_running();
            std::thread::sleep(Duration::from_millis(20));
            kicker.kick();
            assert!(running, "vCPU 0 did not enter wfi after rollback to S0");
            vcpu.join().expect("vcpu 0 thread panicked")
        });
        assert_eq!(
            wfi_exit,
            Ok(VmExit::Interrupted),
            "post-snapshot pending SPI leaked past W1C rollback"
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("pulse preserved irqfd and verify INTID 32 delivers and reaches shutdown".into());
        trigger_file
            .write_all(&1u64.to_ne_bytes())
            .expect("write irqfd 2");
        match machine.vcpus[0]
            .run()
            .expect("run spi irq via preserved irqfd")
        {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data,
            } => assert_eq!(u32::from_le_bytes(data[..4].try_into().unwrap()), 32 + line),
            other => panic!("expected INTID 32 via preserved irqfd, got {other:?}"),
        }
        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown 1"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("rollback in place to S1 and verify saved pending SPI replays".into());
        rollback_in_place(&machine, &state_with_pending_spi).expect("rollback to S1");
        match machine.vcpus[0].run().expect("run spi irq replay from S1") {
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data,
            } => assert_eq!(u32::from_le_bytes(data[..4].try_into().unwrap()), 32 + line),
            other => panic!("expected INTID 32 replay after rollback to S1, got {other:?}"),
        }
        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown 2"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        drop(trigger_file);
        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_rollback_replays_asserted_virtual_timer_in_place() {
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

        note("run until timer asserted, settle and save".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run ready"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let (_, state) = save_machine(&machine);

        for round in 0..2 {
            note(format!("round {round}: expect INTID 27 + shutdown"));
            match machine.vcpus[0].run().expect("run timer irq") {
                VmExit::Mmio {
                    addr: MMIO_A,
                    len: 4,
                    write: true,
                    data,
                } => assert_eq!(u32::from_le_bytes(data[..4].try_into().unwrap()), 27),
                other => panic!("round {round}: expected INTID 27 report, got {other:?}"),
            }
            assert_eq!(
                machine.vcpus[0].run().expect("run shutdown"),
                VmExit::SystemEvent(SystemEvent::Shutdown)
            );
            assert_eq!(machine.vcpus[0].settle(), Ok(None));
            if round == 0 {
                rollback_in_place(&machine, &state).expect("rollback timer state");
            }
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_arm64_rollback_smp_resets_secondary_mp_state_to_stopped() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("build 2-vCPU machine".into());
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

        note("save S0 before CPU_ON (vCPU 1 powered off)".into());
        let (_, state_before_cpu_on) = save_machine(&machine);

        note("boot secondary vCPU 1 and run it".into());
        assert_eq!(machine.vcpus[0].run().expect("run vcpu 0"), cpu_on_ok);
        assert_eq!(
            machine.vcpus[1].run().expect("run vcpu 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 8,
                write: true,
                data: context_id.to_le_bytes(),
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(machine.vcpus[1].settle(), Ok(None));

        note(
            "rollback in place to S0: secondary must return to STOPPED so CPU_ON succeeds again"
                .into(),
        );
        rollback_in_place(&machine, &state_before_cpu_on).expect("rollback to S0");
        assert_eq!(
            machine.vcpus[0]
                .run()
                .expect("run vcpu 0 cpu_on after rollback"),
            cpu_on_ok
        );
        assert_eq!(
            machine.vcpus[1].run().expect("run vcpu 1 after rollback"),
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
fn machine_arm64_rollback_refuses_unsettled_and_mismatched_without_mutating() {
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

        let view = Arm64::machine_view(&machine).to_vec();
        let (_, state_initial) = save_machine(&machine);

        note("run first mmio store (unsettled)".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 4,
                write: true,
                data: [0x11, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        assert_eq!(
            Arm64::prepare_rollback(&machine, &view, &state_initial),
            Err(MachineRestoreError::Platform(
                PlatformError::InvalidArgument
            ))
        );
        assert_eq!(
            Arm64::restore_state_in_place(&machine, &state_initial),
            Err(PlatformError::InvalidArgument)
        );

        note("settle and verify bad view / bad state rejected without mutating live VM".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        let mut bad_view = view.clone();
        bad_view[0] ^= 1;
        assert!(matches!(
            Arm64::prepare_rollback(&machine, &bad_view, &state_initial),
            Err(MachineRestoreError::Mismatch(MachineMismatch::VcpuInit {
                word: 0,
                ..
            }))
        ));
        assert_eq!(
            Arm64::restore_state_in_place(&machine, &state_initial[..state_initial.len() - 4]),
            Err(PlatformError::InvalidArgument)
        );

        // Live VM must remain intact and emit its second store to MMIO_B cleanly.
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Mmio {
                addr: MMIO_B,
                len: 4,
                write: true,
                data: [0x22, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}
