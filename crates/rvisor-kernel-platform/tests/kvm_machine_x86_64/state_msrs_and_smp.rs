use crate::harness::*;

#[test]
fn machine_x86_64_config_encoding_round_trips() {
    for count in [1usize, 2, 4, 255] {
        let vcpus = vec![X86_64VcpuConfig; count];
        let mut buf = Vec::new();
        X86_64::encode_config(&X86_64VmConfig::default(), &vcpus, &mut buf);
        let decoded = X86_64::decode_config(&buf).expect("decode_config");
        assert_eq!(decoded, (X86_64VmConfig::default(), vcpus));
    }

    let mut prefixed = vec![0xde, 0xad];
    X86_64::encode_config(
        &X86_64VmConfig::default(),
        &[X86_64VcpuConfig, X86_64VcpuConfig],
        &mut prefixed,
    );
    assert_eq!(&prefixed[..2], &[0xde, 0xad]);
    assert_eq!(
        X86_64::decode_config(&prefixed[2..]),
        Ok((X86_64VmConfig::default(), vec![X86_64VcpuConfig; 2]))
    );

    let mut valid = Vec::new();
    X86_64::encode_config(&X86_64VmConfig::default(), &[X86_64VcpuConfig], &mut valid);
    for trunc in 0..valid.len() {
        assert_eq!(
            X86_64::decode_config(&valid[..trunc]),
            Err(PlatformError::InvalidArgument)
        );
    }

    let mut wrong_version = valid.clone();
    wrong_version[..8].copy_from_slice(b"RVXC0001");
    assert_eq!(
        X86_64::decode_config(&wrong_version),
        Err(PlatformError::InvalidArgument)
    );

    let mut trailing = valid.clone();
    trailing.push(0);
    assert_eq!(
        X86_64::decode_config(&trailing),
        Err(PlatformError::InvalidArgument)
    );

    let mut zero_vcpus = valid.clone();
    zero_vcpus[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        X86_64::decode_config(&zero_vcpus),
        Err(PlatformError::InvalidArgument)
    );

    let mut too_many = valid;
    too_many[8..12].copy_from_slice(&256u32.to_le_bytes());
    assert_eq!(
        X86_64::decode_config(&too_many),
        Err(PlatformError::InvalidArgument)
    );
}

fn saved_clock(blob: &[u8]) -> u64 {
    let clock_sec = split_state_sections(blob)[1].1;
    u64::from_le_bytes(clock_sec[0..8].try_into().unwrap())
}

#[test]
fn machine_x86_64_restore_does_not_advance_the_clock_by_time_spent_saved() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x42, // mov al, 0x42
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run, settle, save".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x42, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state1 = Vec::new();
        X86_64::save(&machine, &mut state1).expect("save 1");
        let ram_bytes = copy_ram_bytes(&ram);
        let clock1 = saved_clock(&state1);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("sleep 500 ms".into());
        std::thread::sleep(Duration::from_millis(500));

        note("restore and save at once".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state1).expect("restore");
        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save 2");
        let clock2 = saved_clock(&state2);
        let delta_ns = clock2.saturating_sub(clock1);
        eprintln!("clock1={clock1} ns clock2={clock2} ns delta={delta_ns} ns");

        assert!(
            clock2 >= clock1,
            "restored clock moved backwards: {clock2} < {clock1}"
        );
        assert!(
            delta_ns < 250_000_000,
            "restored clock jumped by {delta_ns} ns across 500 ms sleep"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_every_saved_msr() {
    const IA32_TSC: u32 = 0x0000_0010;
    const IA32_SPEC_CTRL: u32 = 0x0000_0048;
    const IA32_SYSENTER_CS: u32 = 0x0000_0174;
    const IA32_SYSENTER_ESP: u32 = 0x0000_0175;
    const IA32_SYSENTER_EIP: u32 = 0x0000_0176;
    const IA32_MTRR_PHYSBASE0: u32 = 0x0000_0200;
    const IA32_MTRR_PHYSMASK0: u32 = 0x0000_0201;
    const IA32_PAT: u32 = 0x0000_0277;
    const IA32_MTRR_DEF_TYPE: u32 = 0x0000_02ff;
    const MSR_STAR: u32 = 0xc000_0081;
    const MSR_LSTAR: u32 = 0xc000_0082;
    const MSR_SFMASK: u32 = 0xc000_0084;
    const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
    const MSR_TSC_AUX: u32 = 0xc000_0103;
    const MSR_KVM_ASYNC_PF_EN: u32 = 0x4b56_4d02;
    const MSR_KVM_ASYNC_PF_INT: u32 = 0x4b56_4d06;

    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0800, &[0u8; 2]).expect("zero cpuid markers");

        let written: &[(u32, u64)] = &[
            (IA32_PAT, 0x0007_0106_0007_0406),
            (MSR_STAR, 0x001b_0008_0000_0000),
            (MSR_LSTAR, 0xffff_ffff_8100_1234),
            (MSR_SFMASK, 0x0000_0000_0004_7700),
            (MSR_KERNEL_GS_BASE, 0xffff_ffff_8200_5678),
            (IA32_SYSENTER_CS, 0x0000_0000_0000_0010),
            (IA32_SYSENTER_ESP, 0x0000_0000_0000_8000),
            (IA32_SYSENTER_EIP, 0x0000_0000_0000_9000),
            (IA32_MTRR_DEF_TYPE, 0x0000_0000_0000_0c06),
            (IA32_MTRR_PHYSBASE0, 0x0000_0000_0010_0006),
            (IA32_MTRR_PHYSMASK0, 0x0000_000f_fff0_0800),
        ];

        let mut code = Vec::new();
        for &(msr, val) in written {
            push_wrmsr(&mut code, msr, val);
        }

        // Write TSC_AUX if CPUID.8000_0001:EDX[27] (RDTSCP) is set.
        code.extend_from_slice(&[
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x80, // mov eax, 0x8000_0001
            0x0f, 0xa2, // cpuid
            0x66, 0xf7, 0xc2, 0x00, 0x00, 0x00, 0x08, // test edx, 1 << 27
        ]);
        let jz_tsc_aux = code.len();
        code.extend_from_slice(&[0x74, 0x00]); // jz skip_tsc_aux
        push_wrmsr(&mut code, MSR_TSC_AUX, 0x2a);
        code.extend_from_slice(&[0xc6, 0x06, 0x01, 0x08, 0x01]); // mov byte ptr [0x0801], 1
        code[jz_tsc_aux + 1] = u8::try_from(code.len() - (jz_tsc_aux + 2)).unwrap();

        // Write IA32_SPEC_CTRL = 1 if CPUID.7.0:EDX[26] (IBRS/IBPB) is set.
        code.extend_from_slice(&[
            0x66, 0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0xf7, 0xc2, 0x00, 0x00, 0x00, 0x04, // test edx, 1 << 26
        ]);
        let jz_spec = code.len();
        code.extend_from_slice(&[0x74, 0x00]); // jz skip_spec_ctrl
        push_wrmsr(&mut code, IA32_SPEC_CTRL, 1);
        code.extend_from_slice(&[0xc6, 0x06, 0x00, 0x08, 0x01]); // mov byte ptr [0x0800], 1
        code[jz_spec + 1] = u8::try_from(code.len() - (jz_spec + 2)).unwrap();

        code.extend_from_slice(&[
            0xb0, 0x55, // mov al, 0x55
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ]);
        ram.write(0x1000, &code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run guest wrmsr sequence".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x55, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut markers = [0u8; 2];
        ram.read(0x0800, &mut markers).expect("read markers");
        let wrote_spec_ctrl = markers[0] != 0;
        let wrote_tsc_aux = markers[1] != 0;

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state1 = Vec::new();
        X86_64::save(&machine, &mut state1).expect("save 1");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and save again".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state1).expect("restore");
        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save 2");

        let msrs1 = saved_msrs(&state1, 0);
        let msrs2 = saved_msrs(&state2, 0);
        assert_eq!(msrs1.len(), msrs2.len());
        eprintln!(
            "saved_msrs count={} wrote_spec_ctrl={wrote_spec_ctrl} wrote_tsc_aux={wrote_tsc_aux}",
            msrs1.len()
        );
        for (&(idx1, val1), &(idx2, val2)) in msrs1.iter().zip(&msrs2) {
            assert_eq!(idx1, idx2);
            eprintln!("  msr 0x{idx1:08x}: state1=0x{val1:016x} state2=0x{val2:016x}");
            if idx1 != IA32_TSC {
                assert_eq!(
                    val2, val1,
                    "MSR 0x{idx1:08x} changed across restore: 0x{val1:016x} -> 0x{val2:016x}"
                );
            }
        }

        for &(msr, expected) in written {
            assert_eq!(
                saved_msr(&state1, 0, msr),
                Some(expected),
                "MSR 0x{msr:08x} mismatch in state1"
            );
            assert_eq!(
                saved_msr(&state2, 0, msr),
                Some(expected),
                "MSR 0x{msr:08x} mismatch in state2"
            );
        }
        if wrote_tsc_aux {
            assert_eq!(saved_msr(&state1, 0, MSR_TSC_AUX), Some(0x2a));
            assert_eq!(saved_msr(&state2, 0, MSR_TSC_AUX), Some(0x2a));
        }
        if wrote_spec_ctrl {
            assert_eq!(saved_msr(&state1, 0, IA32_SPEC_CTRL), Some(1));
            assert_eq!(saved_msr(&state2, 0, IA32_SPEC_CTRL), Some(1));
        }

        // KVM async-PF features are stripped from guest CPUID (#1938 / D11), so their MSRs are
        // not part of the saved MSR list.
        assert!(
            !msrs1.iter().any(|&(i, _)| i == MSR_KVM_ASYNC_PF_INT),
            "MSR_KVM_ASYNC_PF_INT should not be saved when async-PF is masked"
        );
        assert!(
            !msrs1.iter().any(|&(i, _)| i == MSR_KVM_ASYNC_PF_EN),
            "MSR_KVM_ASYNC_PF_EN should not be saved when async-PF is masked"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_an_altered_msr_list() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("capture valid state".into());
        let src = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("build src");
        let mut state = Vec::new();
        X86_64::save(&src, &mut state).expect("save src");
        drop(src);

        let dest = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("build dest");
        let sections = split_state_sections(&state);
        let (msr_section, msr_payload) = sections[14];
        let count = u32::from_le_bytes(msr_payload[0..4].try_into().unwrap()) as usize;
        assert!(count >= 2, "expected at least 2 saved MSRs, got {count}");
        let entry0 = msr_section + 8;
        let entry1 = entry0 + 12;

        note("replace index with unsaved MSR 0x10a".into());
        let mut foreign = state.clone();
        foreign[entry0..entry0 + 4].copy_from_slice(&0x10au32.to_le_bytes());
        assert_eq!(
            X86_64::restore(&dest, &foreign),
            Err(PlatformError::InvalidArgument)
        );

        note("swap two entries".into());
        let mut swapped = state.clone();
        let e0: [u8; 12] = swapped[entry0..entry0 + 12].try_into().unwrap();
        let e1: [u8; 12] = swapped[entry1..entry1 + 12].try_into().unwrap();
        swapped[entry0..entry0 + 12].copy_from_slice(&e1);
        swapped[entry1..entry1 + 12].copy_from_slice(&e0);
        assert_eq!(
            X86_64::restore(&dest, &swapped),
            Err(PlatformError::InvalidArgument)
        );

        note("duplicate entry over neighbour".into());
        let mut dup = state.clone();
        dup[entry1..entry1 + 12].copy_from_slice(&e0);
        assert_eq!(
            X86_64::restore(&dest, &dup),
            Err(PlatformError::InvalidArgument)
        );

        note("valid blob still restores destination".into());
        X86_64::restore(&dest, &state).expect("restore valid blob after refusals");
    });
}

#[test]
fn machine_x86_64_save_restore_two_running_vcpus() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(15), move |note| {
        note("build 2-vcpu machine".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(3 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(
            &kvm,
            &X86_64VmConfig::default(),
            &[X86_64VcpuConfig, X86_64VcpuConfig],
        )
        .expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
        ram.write(0x0500, &[0u8; 12]).expect("zero counters");

        // BSP at 0x1000: enable x2APIC, send INIT then retry SIPI (vector 0x02 -> 0x2000)
        // to APIC ID 1 via ICR (MSR 0x830) until the AP sets [0x0508] = 1, then
        // increment [0x0500] and write to port 0x80.
        let bsp_code: &[u8] = &[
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
            0xba, 0x80, 0x00, // mov dx, 0x0080
            0x66, 0xff, 0x06, 0x00, 0x05, // inc dword ptr [0x0500]
            0x66, 0xa1, 0x00, 0x05, // mov eax, dword ptr [0x0500]
            0x66, 0xef, // out dx, eax
            0xeb, 0xf3, // jmp $-13
        ];
        // AP at 0x2000 (CS=0x0200, IP=0): zero DS, mark [0x0508] = 1, then increment
        // [0x0504] and write to port 0x84.
        let ap_code: &[u8] = &[
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
            0xba, 0x84, 0x00, // mov dx, 0x0084
            0x66, 0xff, 0x06, 0x04, 0x05, // inc dword ptr [0x0504]
            0x66, 0xa1, 0x04, 0x05, // mov eax, dword ptr [0x0504]
            0x66, 0xef, // out dx, eax
            0xeb, 0xf3, // jmp $-13
        ];
        ram.write(0x1000, bsp_code).expect("ram.write bsp");
        ram.write(0x2000, ap_code).expect("ram.write ap");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run both vcpus on separate threads".into());
        let stop = AtomicBool::new(false);
        let seen0 = AtomicU32::new(0);
        let seen1 = AtomicU32::new(0);
        let k0 = machine.vcpus[0].kicker();
        let k1 = machine.vcpus[1].kicker();

        let (mut last0, mut last1) = std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                let mut last = 0u32;
                while !stop.load(Ordering::Acquire) {
                    match machine.vcpus[0].run().expect("run vcpu 0") {
                        VmExit::Pio {
                            port: 0x80,
                            size: 4,
                            write: true,
                            data,
                        } => {
                            let v = u32::from_le_bytes(data);
                            assert_eq!(v, last + 1);
                            last = v;
                            seen0.store(v, Ordering::Release);
                        }
                        VmExit::Interrupted => {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        other => panic!("unexpected vcpu 0 exit: {other:?}"),
                    }
                }
                last
            });
            let t1 = s.spawn(|| {
                let mut last = 0u32;
                while !stop.load(Ordering::Acquire) {
                    match machine.vcpus[1].run().expect("run vcpu 1") {
                        VmExit::Pio {
                            port: 0x84,
                            size: 4,
                            write: true,
                            data,
                        } => {
                            let v = u32::from_le_bytes(data);
                            assert_eq!(v, last + 1);
                            last = v;
                            seen1.store(v, Ordering::Release);
                        }
                        VmExit::Interrupted => {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        other => panic!("unexpected vcpu 1 exit: {other:?}"),
                    }
                }
                last
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if seen0.load(Ordering::Acquire) >= 5 && seen1.load(Ordering::Acquire) >= 5 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Release);
            k0.kick();
            k1.kick();
            let res = (
                t0.join().expect("t0 panicked"),
                t1.join().expect("t1 panicked"),
            );
            assert!(seen0.load(Ordering::Acquire) >= 5, "vcpu 0 did not advance");
            assert!(seen1.load(Ordering::Acquire) >= 5, "vcpu 1 did not advance");
            res
        });

        note("settle and save".into());
        for (vcpu, port, last) in [
            (&machine.vcpus[0], 0x80u16, &mut last0),
            (&machine.vcpus[1], 0x84u16, &mut last1),
        ] {
            loop {
                match vcpu.settle().expect("settle") {
                    None => break,
                    Some(VmExit::Pio {
                        port: p,
                        size: 4,
                        write: true,
                        data,
                    }) if p == port => {
                        let v = u32::from_le_bytes(data);
                        assert_eq!(v, *last + 1);
                        *last = v;
                    }
                    Some(other) => panic!("unexpected settle exit on port 0x{port:x}: {other:?}"),
                }
            }
        }
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into new 2-vcpu machine and continue".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        assert_eq!(machine2.vcpus.len(), 2);
        X86_64::restore(&machine2, &state).expect("restore");

        std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                let mut expected = last0;
                for _ in 0..5 {
                    expected += 1;
                    loop {
                        match machine2.vcpus[0].run().expect("run restored vcpu 0") {
                            VmExit::Interrupted => continue,
                            exit => {
                                assert_eq!(
                                    exit,
                                    VmExit::Pio {
                                        port: 0x80,
                                        size: 4,
                                        write: true,
                                        data: expected.to_le_bytes(),
                                    }
                                );
                                break;
                            }
                        }
                    }
                }
            });
            let t1 = s.spawn(|| {
                let mut expected = last1;
                for _ in 0..5 {
                    expected += 1;
                    loop {
                        match machine2.vcpus[1].run().expect("run restored vcpu 1") {
                            VmExit::Interrupted => continue,
                            exit => {
                                assert_eq!(
                                    exit,
                                    VmExit::Pio {
                                        port: 0x84,
                                        size: 4,
                                        write: true,
                                        data: expected.to_le_bytes(),
                                    }
                                );
                                break;
                            }
                        }
                    }
                }
            });
            t0.join().expect("restored t0 panicked");
            t1.join().expect("restored t1 panicked");
        });

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_returns_the_exit_that_finishing_an_instruction_produces() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // A 2-byte MMIO write straddling a 4 KiB page boundary (0x8fff..0x9001)
        // is split by KVM into two 1-byte fragments within one instruction:
        // `run` returns the first, `settle` completes the instruction by returning
        // the second before reaching the instruction boundary.
        let code: &[u8] = &[
            0xc7, 0x06, 0xff, 0x8f, 0x12, 0x34, // mov word ptr [0x8fff], 0x3412
            0xb0, 0xcc, // mov al, 0xcc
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

        note("run first fragment of split mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: 0x8fff,
                len: 1,
                write: true,
                data: [0x12, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("settle produces second fragment of split mmio write".into());
        assert_eq!(
            machine.vcpus[0].settle(),
            Ok(Some(VmExit::Mmio {
                addr: 0x9000,
                len: 1,
                write: true,
                data: [0x34, 0, 0, 0, 0, 0, 0, 0],
            }))
        );

        note("second settle reaches boundary".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("next run continues after split mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0xcc, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_after_a_kicked_halt_is_at_a_boundary() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0800, &[0u8]).expect("zero marker");
        let code: &[u8] = &[
            0xfa, // cli
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01
            0xf4, // hlt
            0xb0, 0x99, // mov al, 0x99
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

        note("run until halted then kick".into());
        let kicker = machine.vcpus[0].kicker();
        let exit = std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            let mut marker = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut marker).expect("ram.read marker");
                if marker[0] == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(marker[0], 1, "guest did not reach hlt");
            std::thread::sleep(Duration::from_millis(5));
            kicker.kick();
            runner.join().expect("runner panicked").expect("run")
        });
        assert_eq!(exit, VmExit::Interrupted);

        note("settle without blocking and save".into());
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

        note("restore and confirm guest stays halted until kicked".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        let kicker2 = machine2.vcpus[0].kicker();
        let kick_delay = Duration::from_millis(20);
        let (exit2, elapsed) = std::thread::scope(|s| {
            let runner = s.spawn(|| machine2.vcpus[0].run());
            let start_deadline = Instant::now() + Duration::from_secs(5);
            while !machine2.vcpus[0].is_running()
                && !runner.is_finished()
                && Instant::now() < start_deadline
            {
                std::thread::yield_now();
            }
            assert!(
                machine2.vcpus[0].is_running(),
                "restored halted vcpu exited before kick"
            );
            let start = Instant::now();
            std::thread::sleep(kick_delay);
            assert!(
                machine2.vcpus[0].is_running(),
                "restored halted vcpu exited before kick"
            );
            kicker2.kick();
            let exit = runner.join().expect("runner2 panicked").expect("run 2");
            (exit, start.elapsed())
        });
        assert_eq!(exit2, VmExit::Interrupted);
        assert!(
            elapsed >= kick_delay / 2,
            "expected restored vcpu to stay halted until kick, returned after {elapsed:?}"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_avx_registers() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let mut pattern = [0u8; 256];
        for (i, byte) in pattern.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(53).wrapping_add(0x29);
        }
        ram.write(0x0600, &pattern).expect("ram.write ymm pattern");
        ram.write(0x0700, &[0u8; 256]).expect("zero ymm output");

        // 3-entry GDT at 0x0900 (null, 32-bit flat code 0x08, 32-bit flat data 0x10)
        // and GDTR at 0x0920 so VEX-encoded AVX instructions execute in 32-bit protected mode.
        let gdt: [u8; 24] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x0900, &gdt).expect("ram.write gdt");
        let gdtr: [u8; 6] = [23, 0, 0x00, 0x09, 0x00, 0x00];
        ram.write(0x0920, &gdtr).expect("ram.write gdtr");

        // Real-mode preamble at 0x1000: check CPUID.1:ECX for XSAVE (26) + AVX (28),
        // enable CR4.OSXSAVE, set XCR0 = 7, enter 32-bit protected mode at 0x1100.
        let rm_code: &[u8] = &[
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0x0f, 0xa2, // cpuid
            0x66, 0x81, 0xe1, 0x00, 0x00, 0x00, 0x14, // and ecx, 0x1400_0000 (XSAVE | AVX)
            0x66, 0x81, 0xf9, 0x00, 0x00, 0x00, 0x14, // cmp ecx, 0x1400_0000
            0x74, 0x05, // je avx_present
            0xb0, 0x00, // mov al, 0x00
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
            // avx_present:
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x66, 0x25, 0xfb, 0xff, 0xff, 0xff, // and eax, ~0x4 (clear CR0.EM)
            0x66, 0x0d, 0x02, 0x00, 0x00, 0x00, // or eax, 0x2 (set CR0.MP)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0x0f, 0x20, 0xe0, // mov eax, cr4
            0x66, 0x0d, 0x00, 0x06, 0x04,
            0x00, // or eax, 0x0004_0600 (OSFXSR | OSXMMEXCPT | OSXSAVE)
            0x0f, 0x22, 0xe0, // mov cr4, eax
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x66, 0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7 (x87 | SSE | AVX)
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x01, 0xd1, // xsetbv
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x09, // lgdt [0x0920]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x66, 0x0d, 0x01, 0x00, 0x00, 0x00, // or eax, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x00, 0x11, 0x08, 0x00, // jmp far 0x0008:0x1100
        ];
        ram.write(0x1000, rm_code).expect("ram.write rm_code");

        // 32-bit protected mode at 0x1100: load ymm0..ymm7, exit, then store ymm0..ymm7.
        let mut pm_code = vec![
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x10
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
        ];
        for reg in 0u8..8 {
            let addr = 0x0600u32 + u32::from(reg) * 32;
            // vmovdqu ymm{reg}, [addr]
            pm_code.extend_from_slice(&[0xc5, 0xfe, 0x6f, 0x05 | (reg << 3)]);
            pm_code.extend_from_slice(&addr.to_le_bytes());
        }
        pm_code.extend_from_slice(&[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
        ]);
        for reg in 0u8..8 {
            let addr = 0x0700u32 + u32::from(reg) * 32;
            // vmovdqu [addr], ymm{reg}
            pm_code.extend_from_slice(&[0xc5, 0xfe, 0x7f, 0x05 | (reg << 3)]);
            pm_code.extend_from_slice(&addr.to_le_bytes());
        }
        pm_code.extend_from_slice(&[
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ]);
        ram.write(0x1100, &pm_code).expect("ram.write pm_code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("load ymm0..ymm7".into());
        match machine.vcpus[0].run().expect("run 1") {
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x00, 0, 0, 0],
            } => {
                eprintln!("skipping AVX test: guest CPUID lacks XSAVE or AVX");
                drop(machine);
                drop(ram);
                host.release_region(region.id).expect("release_region");
                return;
            }
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            } => {}
            other => panic!("unexpected exit loading ymm0..ymm7: {other:?}"),
        }

        note("settle and save".into());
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

        note("restore and store ymm0..ymm7 back to ram".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );

        let mut readback = [0u8; 256];
        ram2.read(0x0700, &mut readback)
            .expect("readback ymm pattern");
        assert_eq!(readback, pattern);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}
