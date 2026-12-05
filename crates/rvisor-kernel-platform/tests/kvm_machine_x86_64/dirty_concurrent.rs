use crate::harness::*;

fn apply_dirty_pages(copy: &mut [u8], ram: &GuestRam, slot: u32, dirty: &[DirtyPage]) {
    let mut page_buf = [0u8; PAGE];
    for dp in dirty {
        if dp.slot != slot {
            continue;
        }
        let off = dp.page * PAGE as u64;
        ram.read(off, &mut page_buf).expect("ram.read dirty page");
        let start = off as usize;
        copy[start..start + PAGE].copy_from_slice(&page_buf);
    }
}

#[test]
fn machine_x86_64_take_dirty_survives_a_signal_during_the_ring_reset() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(20), move |note| {
        const FIRST_TARGET_PAGE: u64 = 256; // 1 MiB
        const TARGET_PAGES: u64 = 3000;
        let total_pages = (FIRST_TARGET_PAGE + TARGET_PAGES) as usize;

        note("build guest with 3000 target pages".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, total_pages * PAGE);

        // Flat 32-bit GDT at 0x2000: null, 32-bit flat code (0x08), 32-bit flat data (0x10).
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x2000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 23
            0x00, 0x20, 0x00, 0x00, // base = 0x0000_2000
        ];
        ram.write(0x2020, gdtr).expect("ram.write gdtr");

        let code16: &[u8] = &[
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x20, // lgdt [0x2020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1040
        ];
        ram.write(0x1000, code16).expect("ram.write code16");

        let code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x3f, 0x00, 0x00, // mov esp, 0x0000_3ff0
            // Pass 1: write 0x11 to 3000 pages starting at 0x0010_0000.
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000
            0xb9, 0xb8, 0x0b, 0x00, 0x00, // mov ecx, 3000 (0x0bb8)
            // loop1:
            0xc6, 0x07, 0x11, // mov byte ptr [edi], 0x11
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf4, // jnz loop1 (-12)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            // Pass 2: write 0x22 to the same 3000 pages starting at 0x0010_0000.
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000
            0xb9, 0xb8, 0x0b, 0x00, 0x00, // mov ecx, 3000 (0x0bb8)
            // loop2:
            0xc6, 0x07, 0x22, // mov byte ptr [edi], 0x22
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf4, // jnz loop2 (-12)
            0xb0, 0x02, // mov al, 0x02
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
        let mut copy = copy_ram_bytes(&ram);

        note("pass 1: guest writes 3000 pages".into());
        loop {
            match machine.vcpus[0].run().expect("run pass 1") {
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x01, 0, 0, 0],
                } => break,
                VmExit::DirtyRingFull => {
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty during pass 1");
                    apply_dirty_pages(&mut copy, &ram, 0, &batch);
                }
                VmExit::Interrupted => continue,
                other => panic!("unexpected pass 1 exit: {other:?}"),
            }
        }

        note("take_dirty under SIGUSR1 storm".into());
        let target_tid = current_tid();
        let stop_storm = AtomicBool::new(false);
        let signals_sent = AtomicU64::new(0);
        let mut batch1 = Vec::new();
        std::thread::scope(|s| {
            let storm = s.spawn(|| {
                while !stop_storm.load(Ordering::Relaxed) {
                    send_signal_to_thread(target_tid, SIGUSR1);
                    signals_sent.fetch_add(1, Ordering::Release);
                }
            });
            let _stop_storm = SetOnDrop(&stop_storm);

            let wait_deadline = Instant::now() + Duration::from_secs(2);
            while signals_sent.load(Ordering::Acquire) < 32 && Instant::now() < wait_deadline {
                std::thread::yield_now();
            }
            assert!(
                signals_sent.load(Ordering::Acquire) >= 32,
                "signal storm thread did not start"
            );

            machine
                .take_dirty(&mut batch1)
                .expect("take_dirty under SIGUSR1 storm");

            stop_storm.store(true, Ordering::Relaxed);
            storm.join().expect("storm thread panicked");
        });
        apply_dirty_pages(&mut copy, &ram, 0, &batch1);

        note("pass 2: guest overwrites the same 3000 pages".into());
        loop {
            match machine.vcpus[0].run().expect("run pass 2") {
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x02, 0, 0, 0],
                } => break,
                VmExit::DirtyRingFull => {
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty during pass 2");
                    apply_dirty_pages(&mut copy, &ram, 0, &batch);
                }
                VmExit::Interrupted => continue,
                other => panic!("unexpected pass 2 exit: {other:?}"),
            }
        }

        note("settle and final take_dirty".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut batch2 = Vec::new();
        machine.take_dirty(&mut batch2).expect("final take_dirty");
        apply_dirty_pages(&mut copy, &ram, 0, &batch2);

        let actual = copy_ram_bytes(&ram);
        if copy != actual {
            let mismatched_pages: usize = (0..total_pages)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            let target_mismatched: usize = (FIRST_TARGET_PAGE as usize
                ..(FIRST_TARGET_PAGE + TARGET_PAGES) as usize)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            panic!(
                "monitor copy diverged from guest RAM: {mismatched_pages} mismatched pages total \
                 ({target_mismatched}/{TARGET_PAGES} target pages lost; batch1={}, batch2={})",
                batch1.len(),
                batch2.len()
            );
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_copy_converges_under_concurrent_guest_and_device_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(20), move |note| {
        const TOTAL_PAGES: usize = 512;
        const GUEST_FIRST_PAGE: usize = 64;
        const GUEST_PAGE_COUNT: usize = 256;
        const DEV_FIRST_PAGE: usize = 256; // overlaps guest on 256..320
        const DEV_END_PAGE: usize = 448;

        note("build 2 MiB guest".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, TOTAL_PAGES * PAGE);
        ram.write(0x0500, &[0u8; 4]).expect("zero guest counter");

        // Flat 32-bit GDT at 0x2000: null, 32-bit flat code (0x08), 32-bit flat data (0x10).
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x2000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 23
            0x00, 0x20, 0x00, 0x00, // base = 0x0000_2000
        ];
        ram.write(0x2020, gdtr).expect("ram.write gdtr");

        let code16: &[u8] = &[
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x20, // lgdt [0x2020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1040
        ];
        ram.write(0x1000, code16).expect("ram.write code16");

        // 32-bit protected mode at 0x1040: write a rolling byte pattern across
        // pages 64..320 (0x0004_0000..0x0014_0000) and increment dword [0x0500].
        let code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x3f, 0x00, 0x00, // mov esp, 0x0000_3ff0
            0x31, 0xdb, // xor ebx, ebx
            // outer_loop:
            0xfe, 0xc3, // inc bl
            0xbf, 0x00, 0x00, 0x04, 0x00, // mov edi, 0x0004_0000 (page 64)
            0xb9, 0x00, 0x01, 0x00, 0x00, // mov ecx, 256 (pages 64..320)
            // inner_loop:
            0x88, 0x1f, // mov byte ptr [edi], bl
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf5, // jnz inner_loop (-11)
            0xff, 0x05, 0x00, 0x05, 0x00, 0x00, // inc dword ptr [0x0500]
            0xeb, 0xe1, // jmp outer_loop (-31)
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
        let mut copy = copy_ram_bytes(&ram);

        let read_guest_rounds = |ram: &GuestRam| -> u32 {
            let mut buf = [0u8; 4];
            ram.read(0x0500, &mut buf).expect("read guest counter");
            u32::from_le_bytes(buf)
        };

        let stop_vcpu = AtomicBool::new(false);
        let stop_device = AtomicBool::new(false);
        let device_rounds = AtomicU64::new(0);
        let kicker = machine.vcpus[0].kicker();
        let vcpu_dirty_queue: Mutex<Vec<DirtyPage>> = Mutex::new(Vec::new());

        let mut total_monitor_dirty = 0usize;
        std::thread::scope(|s| {
            note("spawn vcpu and device writer threads".into());
            let vcpu_thread = s.spawn(|| {
                while !stop_vcpu.load(Ordering::Acquire) {
                    match machine.vcpus[0].run().expect("run vcpu") {
                        VmExit::DirtyRingFull => {
                            let mut batch = Vec::new();
                            machine
                                .take_dirty(&mut batch)
                                .expect("take_dirty on DirtyRingFull");
                            vcpu_dirty_queue.lock().unwrap().extend(batch);
                        }
                        VmExit::Interrupted => {
                            if stop_vcpu.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        other => panic!("unexpected vcpu exit: {other:?}"),
                    }
                }
            });

            let dev_thread = s.spawn(|| {
                let mut iter = 0u64;
                while !stop_device.load(Ordering::Acquire) {
                    iter += 1;
                    let val = (iter & 0xff) as u8;
                    let payload = [val; 16];
                    for page in DEV_FIRST_PAGE..DEV_END_PAGE {
                        let base = (page * PAGE) as u64;
                        ram.write(base + 16, &payload)
                            .expect("device write offset 16");
                        if page < DEV_FIRST_PAGE + 16 {
                            ram.write(base, &[val ^ 0x55])
                                .expect("device write shared offset 0");
                        }
                    }
                    device_rounds.store(iter, Ordering::Release);
                    std::thread::yield_now();
                }
            });
            let _kick = KickOnDrop(kicker.clone());
            let _stop_vcpu = SetOnDrop(&stop_vcpu);
            let _stop_device = SetOnDrop(&stop_device);

            note("wait for both writers to make progress".into());
            let start_deadline = Instant::now() + Duration::from_secs(5);
            while (read_guest_rounds(&ram) < 2 || device_rounds.load(Ordering::Acquire) < 2)
                && Instant::now() < start_deadline
            {
                std::thread::yield_now();
            }
            assert!(
                read_guest_rounds(&ram) >= 2,
                "guest did not advance before monitor rounds"
            );
            assert!(
                device_rounds.load(Ordering::Acquire) >= 2,
                "device thread did not advance before monitor rounds"
            );

            note("run monitor take_dirty + copy rounds while both run".into());
            let rounds_deadline = Instant::now() + Duration::from_secs(10);
            for _ in 0..10 {
                let mut batch = Vec::new();
                machine
                    .take_dirty(&mut batch)
                    .expect("monitor take_dirty while running");
                {
                    let mut queued = vcpu_dirty_queue.lock().unwrap();
                    batch.append(&mut *queued);
                }
                total_monitor_dirty += batch.len();
                apply_dirty_pages(&mut copy, &ram, 0, &batch);

                let prev_guest = read_guest_rounds(&ram);
                let prev_dev = device_rounds.load(Ordering::Acquire);
                while (read_guest_rounds(&ram) == prev_guest
                    || device_rounds.load(Ordering::Acquire) == prev_dev)
                    && Instant::now() < rounds_deadline
                {
                    std::thread::yield_now();
                }
            }

            note("stop device thread and park vcpu".into());
            stop_device.store(true, Ordering::Release);
            dev_thread.join().expect("device thread panicked");

            stop_vcpu.store(true, Ordering::Release);
            kicker.kick();
            vcpu_thread.join().expect("vcpu thread panicked");
        });

        note("settle, final take_dirty, and verify byte-for-byte equality".into());
        loop {
            match machine.vcpus[0].settle().expect("settle") {
                None => break,
                Some(VmExit::DirtyRingFull) => {
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty during settle");
                    vcpu_dirty_queue.lock().unwrap().extend(batch);
                }
                Some(VmExit::Interrupted) => continue,
                Some(other) => panic!("unexpected settle exit: {other:?}"),
            }
        }
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        let queued = vcpu_dirty_queue.into_inner().unwrap();
        apply_dirty_pages(&mut copy, &ram, 0, &queued);
        apply_dirty_pages(&mut copy, &ram, 0, &final_batch);

        assert!(
            total_monitor_dirty >= GUEST_PAGE_COUNT,
            "expected substantial dirty activity during monitor rounds, got {total_monitor_dirty}"
        );

        let actual = copy_ram_bytes(&ram);
        if copy != actual {
            let mismatched_pages: Vec<usize> = (0..TOTAL_PAGES)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .collect();
            panic!(
                "monitor copy diverged from guest RAM on {} pages (first 16: {:?}, guest range {}..{}, dev range {}..{})",
                mismatched_pages.len(),
                &mismatched_pages[..mismatched_pages.len().min(16)],
                GUEST_FIRST_PAGE,
                GUEST_FIRST_PAGE + GUEST_PAGE_COUNT,
                DEV_FIRST_PAGE,
                DEV_END_PAGE
            );
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_two_vcpus_dirty_concurrently_and_both_fill_their_rings() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        const FIRST_TARGET_PAGE: u64 = 256; // 1 MiB
        const PAGES_PER_VCPU: u64 = 6144; // > 4096 dirty ring entries
        const VCPU1_FIRST_PAGE: u64 = FIRST_TARGET_PAGE + PAGES_PER_VCPU;
        let total_pages = (FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU) as usize;

        note("build 2-vcpu machine".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host
            .alloc_backing(total_pages * PAGE)
            .expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(
            &kvm,
            &X86_64VmConfig::default(),
            &[X86_64VcpuConfig, X86_64VcpuConfig],
        )
        .expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
        ram.write(0x0500, &[0u8; 16]).expect("zero handshake flags");

        // Shared flat 32-bit GDT at 0x3000 and GDTR at 0x3020.
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x3000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 23
            0x00, 0x30, 0x00, 0x00, // base = 0x0000_3000
        ];
        ram.write(0x3020, gdtr).expect("ram.write gdtr");

        // BSP 16-bit entry at 0x1000: wake AP at 0x2000 via x2APIC INIT+SIPI,
        // wait for [0x0508] != 0, then enter 32-bit protected mode at 0x1080.
        let bsp_code16: &[u8] = &[
            0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b (IA32_APICBASE)
            0x0f, 0x32, // rdmsr
            0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, // or eax, 0x0c00 (APIC + x2APIC enable)
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f (SVR)
            0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830 (ICR)
            0x66, 0xb8, 0x00, 0x45, 0x00, 0x00, // mov eax, 0x4500 (INIT assert)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            // send_sipi:
            0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI vector 0x02 -> 0x2000)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            0xbb, 0x00, 0x04, // mov bx, 0x0400
            0x4b, // dec bx
            0x75, 0xfd, // jnz $-1
            0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
            0x74, 0xe5, // jz send_sipi
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x30, // lgdt [0x3020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x80, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1080
        ];
        ram.write(0x1000, bsp_code16).expect("ram.write bsp_code16");

        // BSP 32-bit payload at 0x1080: wait for AP in protected mode ([0x0509] != 0),
        // then loop writing 6144 pages starting at 0x0010_0000 and signalling port 0x80.
        let bsp_code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x4f, 0x00, 0x00, // mov esp, 0x0000_4ff0 (page 4)
            // wait_ap:
            0x80, 0x3d, 0x09, 0x05, 0x00, 0x00, 0x00, // cmp byte ptr [0x0509], 0
            0x74, 0xf7, // jz wait_ap (-9)
            0xb3, 0x30, // mov bl, 0x30
            // pass_loop:
            0xfe, 0xc3, // inc bl
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000 (page 256)
            0xb9, 0x00, 0x18, 0x00, 0x00, // mov ecx, 6144 (0x1800)
            // page_loop:
            0x88, 0x1f, // mov byte ptr [edi], bl
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf5, // jnz page_loop (-11)
            0x88, 0xd8, // mov al, bl
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xe3, // jmp pass_loop (-29)
        ];
        ram.write(0x1080, bsp_code32).expect("ram.write bsp_code32");

        // AP 16-bit entry at 0x2000 (CS=0x0200, IP=0): mark [0x0508] = 1 and enter
        // 32-bit protected mode at 0x2040.
        let ap_code16: &[u8] = &[
            0xfa, // cli
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x30, // lgdt [0x3020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x20, 0x08, 0x00, // jmp far 0x0008:0x2040
        ];
        ram.write(0x2000, ap_code16).expect("ram.write ap_code16");

        // AP 32-bit payload at 0x2040: set [0x0509] = 1, then loop writing 6144 pages
        // starting at 0x0190_0000 (page 6400) and signalling port 0x84.
        let ap_code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x5f, 0x00, 0x00, // mov esp, 0x0000_5ff0 (page 5)
            0xc6, 0x05, 0x09, 0x05, 0x00, 0x00, 0x01, // mov byte ptr [0x0509], 1
            0xb3, 0x70, // mov bl, 0x70
            // pass_loop:
            0xfe, 0xc3, // inc bl
            0xbf, 0x00, 0x00, 0x90, 0x01, // mov edi, 0x0190_0000 (page 6400)
            0xb9, 0x00, 0x18, 0x00, 0x00, // mov ecx, 6144 (0x1800)
            // page_loop:
            0x88, 0x1f, // mov byte ptr [edi], bl
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf5, // jnz page_loop (-11)
            0x88, 0xd8, // mov al, bl
            0xe6, 0x84, // out 0x84, al
            0xeb, 0xe3, // jmp pass_loop (-29)
        ];
        ram.write(0x2040, ap_code32).expect("ram.write ap_code32");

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

        note("run both vcpus concurrently until each fills its dirty ring".into());
        let ((ring_full_0, last_val_0, dirty_0), (ring_full_1, last_val_1, dirty_1)) =
            std::thread::scope(|s| {
                let t0 = s.spawn(|| {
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
                            VmExit::Pio {
                                port: 0x80,
                                size: 1,
                                write: true,
                                data,
                            } => {
                                if ring_full >= 1 {
                                    return (ring_full, data[0], local_dirty);
                                }
                            }
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 0 exit: {other:?}"),
                        }
                    }
                });

                let t1 = s.spawn(|| {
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
                            VmExit::Pio {
                                port: 0x84,
                                size: 1,
                                write: true,
                                data,
                            } => {
                                if ring_full >= 1 {
                                    return (ring_full, data[0], local_dirty);
                                }
                            }
                            VmExit::Interrupted => continue,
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
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut final_dirty = Vec::new();
        machine
            .take_dirty(&mut final_dirty)
            .expect("final take_dirty");

        let mut all_dirty: BTreeSet<DirtyPage> = BTreeSet::new();
        all_dirty.extend(dirty_0);
        all_dirty.extend(dirty_1);
        all_dirty.extend(final_dirty);

        let reported: Vec<DirtyPage> = all_dirty.into_iter().collect();
        let required: BTreeSet<DirtyPage> = (FIRST_TARGET_PAGE
            ..FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU)
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> =
            (0u64..=5).map(|page| DirtyPage { slot: 0, page }).collect();
        assert_dirty_set(&reported, &required, &allowed_extra);

        let mut b = [0u8; 1];
        ram.read(FIRST_TARGET_PAGE * PAGE as u64, &mut b)
            .expect("read vcpu 0 first page");
        assert_eq!(b, [last_val_0]);
        ram.read((VCPU1_FIRST_PAGE - 1) * PAGE as u64, &mut b)
            .expect("read vcpu 0 last page");
        assert_eq!(b, [last_val_0]);
        ram.read(VCPU1_FIRST_PAGE * PAGE as u64, &mut b)
            .expect("read vcpu 1 first page");
        assert_eq!(b, [last_val_1]);
        ram.read(
            (FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU - 1) * PAGE as u64,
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
fn machine_x86_64_dirty_tracks_guest_writes_on_privately_mapped_piece() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("create backing file and reserved GuestRam".into());
        let tmp = temp_dir("kvm-dirty-map-piece");
        let img_path = tmp.path().join("ram.img");
        let mut original = vec![0u8; 12 * PAGE];
        for p in 0..12usize {
            original[p * PAGE..(p + 1) * PAGE].fill(0x40u8 + p as u8);
        }
        fs::write(&img_path, &original).expect("write backing file");
        let file = File::open(&img_path).expect("open backing file");

        let ram = GuestRam::reserve((16 * PAGE) as u64).expect("GuestRam::reserve");
        ram.map_piece((2 * PAGE) as u64, file.as_fd(), 0, (12 * PAGE) as u64)
            .expect("GuestRam::map_piece");
        // Pre-populate pages 5 (read-only by guest) and 7 (written by guest) so
        // both cold-PTE and pre-populated-PTE private file pages are tested.
        ram.populate_read((5 * PAGE) as u64, PAGE as u64)
            .expect("populate_read page 5");
        ram.populate_read((7 * PAGE) as u64, PAGE as u64)
            .expect("populate_read page 7");

        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]  (read unpopulated page 4)
            0xe6, 0x81, // out 0x81, al
            0xa0, 0x00, 0x50, // mov al, [0x5000]  (read populated page 5)
            0xe6, 0x82, // out 0x82, al
            0xc6, 0x06, 0x00, 0x60, 0xaa, // mov byte ptr [0x6000], 0xaa (write page 6)
            0xc6, 0x06, 0x00, 0x70, 0xbb, // mov byte ptr [0x7000], 0xbb (write page 7)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &ram, false)
            .expect("vm.set_ram reserved");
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
            machine.vcpus[0].run().expect("run read page 4"),
            VmExit::Pio {
                port: 0x81,
                size: 1,
                write: true,
                data: [0x42, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run read page 5"),
            VmExit::Pio {
                port: 0x82,
                size: 1,
                write: true,
                data: [0x43, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run done"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        let required: BTreeSet<DirtyPage> = [6u64, 7]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 4 }));
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 5 }));
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 8 }));

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        note("monitor write to mapped page is also reported".into());
        ram.write((8 * PAGE) as u64, &[0xcc])
            .expect("monitor write page 8");
        let mut mon_dirty = Vec::new();
        machine
            .take_dirty(&mut mon_dirty)
            .expect("take_dirty after monitor write");
        assert_eq!(mon_dirty, vec![DirtyPage { slot: 0, page: 8 }]);

        let mut check = [0u8; 1];
        ram.read(0x4000, &mut check).expect("read page 4");
        assert_eq!(check, [0x42]);
        ram.read(0x6000, &mut check).expect("read page 6");
        assert_eq!(check, [0xaa]);
        ram.read(0x7000, &mut check).expect("read page 7");
        assert_eq!(check, [0xbb]);
        ram.read(0x8000, &mut check).expect("read page 8");
        assert_eq!(check, [0xcc]);

        drop(machine);
        drop(ram);
        drop(file);
        assert_eq!(
            fs::read(&img_path).expect("read backing file"),
            original,
            "guest and monitor writes must not modify the backing file"
        );
    });
}

#[test]
fn vm_set_ram_rejects_slot_above_u16_max() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");

        for bad_slot in [u16::MAX as u32 + 1, 1 << 16, (1 << 16) | 1, u32::MAX] {
            assert_eq!(
                machine.vm.set_ram(bad_slot, 0, &ram, false),
                Err(PlatformError::InvalidArgument),
                "slot {bad_slot:#x} must be rejected"
            );
        }

        machine
            .vm
            .set_ram(0, 0, &ram, false)
            .expect("valid slot 0 must still succeed");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}
