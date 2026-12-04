use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState};
use rvisor_kernel_platform::{
    BackingRegistry, DirtyPage, GuestRam, Kicker, LinuxHost, MachineArch, SystemEvent, VmExit,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::asm_guests::*;
use crate::helpers::*;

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
