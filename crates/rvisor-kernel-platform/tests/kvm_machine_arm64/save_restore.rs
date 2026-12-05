use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{
    Arm64, Arm64BootState, Arm64CpuTag, Arm64VcpuConfig, Arm64VmConfig,
};
use rvisor_kernel_platform::{GuestRam, MachineArch, SystemEvent, VmExit};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use crate::asm_guests::*;
use crate::helpers::*;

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
    assert_eq!(pairs + pair_count * 16 + 12, view.len());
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
        "machine view: {} bytes, fingerprint {fingerprint:016x}, {id_count} register ids, {pair_count} identification pairs, MIDR_EL1={:#x}, CNTFRQ_EL0={cntfrq} Hz, DCZID_EL0={dczid:#x}, GICD_TYPER={:#x}, GICD_IIDR={:#x}, GICD_TYPER2={:#x}",
        view.len(),
        doubleword(value_offset(MIDR_EL1)),
        word(view.len() - 12),
        word(view.len() - 8),
        word(view.len() - 4),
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
    assert_eq!(
        Arm64::prepare_restore(&dest, &view[..view.len() - 1], &state),
        Err(MachineRestoreError::Platform(
            PlatformError::InvalidArgument
        ))
    );
}

#[test]
fn machine_arm64_config_encoding_round_trips() {
    for (ipa_bits, dist, redist, count, cpu_tag) in [
        (32u8, 0x0800_0000u64, 0x080a_0000u64, 1usize, None),
        (40, 0x0800_0000, 0x080a_0000, 2, Some(Arm64CpuTag::Arm64V82)),
        (
            48,
            0x1000_0000,
            0x2000_0000,
            8,
            Some(Arm64CpuTag::Arm64NeoverseV2),
        ),
    ] {
        let vm_cfg = Arm64VmConfig {
            ipa_bits,
            gic_dist_addr: dist,
            gic_redist_addr: redist,
            cpu_tag,
        };
        let vcpus = vec![Arm64VcpuConfig; count];
        let mut buf = Vec::new();
        Arm64::encode_config(&vm_cfg, &vcpus, &mut buf);
        assert_eq!(buf.len(), 30);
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
    wrong_magic[..8].copy_from_slice(b"RVAC0001");
    assert_eq!(
        Arm64::decode_config(&wrong_magic),
        Err(PlatformError::InvalidArgument)
    );
    wrong_magic[..8].copy_from_slice(b"BADMAGIC");
    assert_eq!(
        Arm64::decode_config(&wrong_magic),
        Err(PlatformError::InvalidArgument)
    );

    for bad_tag in [3u8, 42, u8::MAX] {
        let mut bad = valid.clone();
        bad[29] = bad_tag;
        assert_eq!(
            Arm64::decode_config(&bad),
            Err(PlatformError::InvalidArgument)
        );
    }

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
