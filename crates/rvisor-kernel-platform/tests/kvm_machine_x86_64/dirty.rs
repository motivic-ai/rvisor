use crate::harness::*;

#[test]
fn machine_x86_64_dirty_reports_pages_the_guest_wrote() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        assert_eq!(dirty_page_bytes(), PAGE as u64);
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 32 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x30, 0x11, // mov byte ptr [0x3000], 0x11
            0xc6, 0x06, 0x10, 0x50, 0x22, // mov byte ptr [0x5010], 0x22
            0xc6, 0x06, 0x00, 0xa0, 0x33, // mov byte ptr [0xa000], 0x33
            0xc6, 0x06, 0x00, 0xf0, 0x44, // mov byte ptr [0xf000], 0x44
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        let required: BTreeSet<DirtyPage> = [3, 5, 10, 15]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_reports_pages_written_through_guest_ram() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("write single byte, cross-page range, and exact page-boundary range".into());
        ram.write(PAGE as u64 + 7, &[0xaa]).expect("write 1 byte");
        ram.write(3 * PAGE as u64 - 2, &[0xbb, 0xcc, 0xdd, 0xee])
            .expect("write crossing boundary");
        let to_boundary = vec![0x11u8; PAGE - 100];
        ram.write(5 * PAGE as u64 + 100, &to_boundary)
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
        let mut buf = vec![0u8; 8 * PAGE];
        ram.read(0, &mut buf).expect("read all");
        let mut after_read = Vec::new();
        machine
            .take_dirty(&mut after_read)
            .expect("take_dirty after read");
        assert!(after_read.is_empty());

        note("pre-existing entries in out are left untouched".into());
        let sentinel = DirtyPage { slot: 99, page: 42 };
        let mut with_prefix = vec![sentinel];
        ram.write(7 * PAGE as u64, &[0x55]).expect("write page 7");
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
fn machine_x86_64_dirty_is_the_union_of_guest_and_device_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 16 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x20, 0x11, // mov byte ptr [0x2000], 0x11
            0xc6, 0x06, 0x00, 0x40, 0x22, // mov byte ptr [0x4000], 0x22
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("guest writes pages 2 and 4".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        note("device writes pages 4 (overlap) and 6".into());
        ram.write(0x4100, &[0x33]).expect("ram.write page 4");
        ram.write(0x6000, &[0x44]).expect("ram.write page 6");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = [2, 4, 6]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);
        assert_eq!(
            dirty
                .iter()
                .filter(|&&d| d == DirtyPage { slot: 0, page: 4 })
                .count(),
            1
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_ignores_writes_before_tracking_started() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 16 * PAGE);
        ram.write(0x2000, &[0x11]).expect("device write before");
        ram.write(0x3000, &[0x22]).expect("device write before");
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x40, 0x33, // mov byte ptr [0x4000], 0x33
            0xc6, 0x06, 0x00, 0x50, 0x44, // mov byte ptr [0x5000], 0x44
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("guest writes before tracking".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        ram.write(0x6000, &[0x55])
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
fn machine_x86_64_dirty_ring_full_exit_is_resumable() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(20), move |note| {
        const FIRST_TARGET_PAGE: u64 = 256; // 1 MiB
        const TARGET_PAGES: u64 = 8192;
        let total_pages = (FIRST_TARGET_PAGE + TARGET_PAGES) as usize;

        note("build 33 MiB guest".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, total_pages * PAGE);

        // Flat 32-bit GDT at 0x2000 (page 2): null, 32-bit flat code (0x08), 32-bit flat data (0x10).
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null descriptor
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x2000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 24 - 1 = 23
            0x00, 0x20, 0x00, 0x00, // base = 0x0000_2000
        ];
        ram.write(0x2020, gdtr).expect("ram.write gdtr");

        // 16-bit real-mode entry at 0x1000: enter 32-bit protected mode (paging off) and jump to 0x1040.
        let code16: &[u8] = &[
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x20, // lgdt [0x2020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1040
        ];
        ram.write(0x1000, code16).expect("ram.write code16");

        // 32-bit protected-mode payload at 0x1040: load flat data segments, write one byte to
        // each of 8,192 pages starting at 1 MiB (0x0010_0000), then emit a byte on port 0x80.
        let code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x3f, 0x00, 0x00, // mov esp, 0x0000_3ff0 (stack in page 3)
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000 (page 256)
            0xb9, 0x00, 0x20, 0x00, 0x00, // mov ecx, 8192 (0x2000)
            // loop:
            0xc6, 0x07, 0x5a, // mov byte ptr [edi], 0x5a
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf4, // jnz loop (-12)
            0xb0, 0xdd, // mov al, 0xdd
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1040, code32).expect("ram.write code32");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("run until port 0x80 exit, harvesting on DirtyRingFull".into());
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
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0xdd, 0, 0, 0],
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
            "machine_x86_64_dirty_ring_full_exit_is_resumable: DirtyRingFull exits = {ring_full_exits}, total dirty pages = {}",
            all_dirty.len()
        );
        assert!(
            ring_full_exits >= 1,
            "expected at least one VmExit::DirtyRingFull"
        );

        let reported: Vec<DirtyPage> = all_dirty.into_iter().collect();
        let required: BTreeSet<DirtyPage> = (FIRST_TARGET_PAGE..FIRST_TARGET_PAGE + TARGET_PAGES)
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        // Code (page 1), GDT (page 2), stack (page 3).
        let allowed_extra: BTreeSet<DirtyPage> = [1, 2, 3]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        assert_dirty_set(&reported, &required, &allowed_extra);

        let mut first_byte = [0u8; 1];
        let mut last_byte = [0u8; 1];
        ram.read(FIRST_TARGET_PAGE * PAGE as u64, &mut first_byte)
            .expect("read first written page");
        ram.read(
            (FIRST_TARGET_PAGE + TARGET_PAGES - 1) * PAGE as u64,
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
fn machine_x86_64_take_dirty_while_a_vcpu_runs() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 4 * PAGE);
        let code: &[u8] = &[
            0xfe, 0x06, 0x00, 0x20, // inc byte ptr [0x2000]
            0xeb, 0xfa, // jmp 0x1000 (-6)
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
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
            let _kick_guard = KickOnDrop(kicker.clone());

            note("wait for guest to start writing page 2".into());
            let mut val = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x2000, &mut val).expect("ram.read");
                if val[0] != 0 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_ne!(val[0], 0, "guest did not write page 2");
            assert!(machine.vcpus[0].is_running());

            note("call take_dirty repeatedly while vcpu runs".into());
            let mut takes = 0usize;
            let mut takes_while_running = 0usize;
            let mut takes_reporting_the_page = 0usize;
            let take_deadline = Instant::now() + Duration::from_secs(5);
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
                    let mut prev = [0u8; 1];
                    ram.read(0x2000, &mut prev).expect("ram.read prev");
                    let mut cur = prev;
                    while cur[0] == prev[0] && Instant::now() < take_deadline {
                        std::thread::yield_now();
                        ram.read(0x2000, &mut cur).expect("ram.read cur");
                    }
                    assert_ne!(
                        cur[0], prev[0],
                        "guest counter at 0x2000 did not advance after take_dirty"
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
            let vcpu_dirty = runner.join().expect("vcpu thread panicked");
            observed.extend(vcpu_dirty);
        });

        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        observed.extend(final_batch);

        let reported: Vec<DirtyPage> = observed.into_iter().collect();
        let required: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 2 }].into();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&reported, &required, &allowed_extra);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_covers_ram_added_after_tracking_started() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region0 = host.alloc_backing(4 * PAGE).expect("alloc region0");
        let region1 = host.alloc_backing(4 * PAGE).expect("alloc region1");
        let ram0 = GuestRam::map(&registry, region0.id).expect("map ram0");
        let ram1 = GuestRam::map(&registry, region1.id).expect("map ram1");

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &ram0, false)
            .expect("set_ram slot 0");

        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x50, 0x77, // mov byte ptr [0x5000], 0x77 (slot 1, page 1)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram0.write(0x1000, code).expect("ram0.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("start tracking before slot 1 is added".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        // Pre-existing written bit on ram1 is kept when set_ram attaches it while tracking.
        ram1.write(3 * PAGE as u64, &[0x99])
            .expect("ram1.write page 3 before set_ram");
        machine
            .vm
            .set_ram(1, 0x4000, &ram1, false)
            .expect("set_ram slot 1 after start");
        ram1.write(2 * PAGE as u64, &[0x88])
            .expect("ram1.write page 2 after set_ram");

        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = [1, 2, 3]
            .into_iter()
            .map(|page| DirtyPage { slot: 1, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        drop(machine);
        drop(ram1);
        drop(ram0);
        host.release_region(region1.id).expect("release region1");
        host.release_region(region0.id).expect("release region0");
    });
}

#[test]
fn machine_x86_64_dirty_read_only_slot_reports_no_guest_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let rw_region = host.alloc_backing(2 * PAGE).expect("alloc rw");
        let ro_region = host.alloc_backing(PAGE).expect("alloc ro");
        let rw_ram = GuestRam::map(&registry, rw_region.id).expect("map rw");
        let ro_ram = GuestRam::map(&registry, ro_region.id).expect("map ro");

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &rw_ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, 0x4000, &ro_ram, true)
            .expect("set_ram slot 1 ro");

        ro_ram.write(0, &[0x5c]).expect("ro_ram.write");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, byte ptr [0x4000]
            0xe6, 0x80, // out 0x80, al
            0xc6, 0x06, 0x00, 0x40, 0x99, // mov byte ptr [0x4000], 0x99
        ];
        rw_ram.write(0x1000, code).expect("rw_ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5c, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Mmio {
                addr: 0x4000,
                len: 1,
                write: true,
                data: [0x99, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = BTreeSet::new();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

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
fn machine_x86_64_dirty_tracking_state_errors() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 4 * PAGE);
        let code: &[u8] = &[
            0xfe, 0x06, 0x00, 0x20, // inc byte ptr [0x2000]
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xf6, // jmp 0x1000 (-10)
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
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

        note("writes while stopped are ignored after restart".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run while stopped"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        ram.write(3 * PAGE as u64, &[0xab])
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
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        let mut dirty = Vec::new();
        machine
            .take_dirty(&mut dirty)
            .expect("take_dirty after run");
        let required: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 2 }].into();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_same_ram_in_two_slots_is_reported_under_both() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(4 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, 0x10000, &ram, false)
            .expect("set_ram slot 1");

        // Guest code at 0x0500 (page 0): writes page 2 through slot 0 (GPA 0x02000)
        // and page 3 through slot 1 (GPA 0x13000 via ES=0x1000).
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x20, 0x77, // mov byte ptr [0x2000], 0x77
            0xb8, 0x00, 0x10, // mov ax, 0x1000
            0x8e, 0xc0, // mov es, ax
            0x26, 0xc6, 0x06, 0x00, 0x30, 0x88, // mov byte ptr es:[0x3000], 0x88
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x0500, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x0500,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("device writes report under both slots".into());
        ram.write(PAGE as u64, &[0x42]).expect("write page 1");
        ram.write(3 * PAGE as u64, &[0x99]).expect("write page 3");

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
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut guest_dirty = Vec::new();
        machine
            .take_dirty(&mut guest_dirty)
            .expect("take_dirty after guest write");
        let required: BTreeSet<DirtyPage> = [
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 0, page: 3 },
            DirtyPage { slot: 1, page: 2 },
            DirtyPage { slot: 1, page: 3 },
        ]
        .into();
        let allowed_extra: BTreeSet<DirtyPage> = [
            DirtyPage { slot: 0, page: 0 },
            DirtyPage { slot: 1, page: 0 },
        ]
        .into();
        assert_dirty_set(&guest_dirty, &required, &allowed_extra);

        let mut b2 = [0u8; 1];
        let mut b3 = [0u8; 1];
        ram.read(0x2000, &mut b2).expect("read page 2");
        ram.read(0x3000, &mut b3).expect("read page 3");
        assert_eq!(b2, [0x77]);
        assert_eq!(b3, [0x88]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restored_machine_starts_untracked_and_can_be_tracked() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build and run source machine with tracking active".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 4 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xc6, 0x06, 0x00, 0x20, 0x55, // mov byte ptr [0x2000], 0x55
            0xc6, 0x06, 0x00, 0x30, 0x66, // mov byte ptr [0x3000], 0x66
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking on source");
        assert_eq!(
            machine.vcpus[0].run().expect("run source"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into fresh machine and verify tracking starts off".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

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
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );

        machine2
            .take_dirty(&mut dirty)
            .expect("take_dirty on restored");
        let required: BTreeSet<DirtyPage> = [2, 3]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}
