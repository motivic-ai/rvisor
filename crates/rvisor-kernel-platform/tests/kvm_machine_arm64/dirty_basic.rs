use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState};
use rvisor_kernel_platform::{
    BackingRegistry, DirtyPage, GuestRam, LinuxHost, MachineArch, VmExit,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::asm_guests::*;
use crate::helpers::*;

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
