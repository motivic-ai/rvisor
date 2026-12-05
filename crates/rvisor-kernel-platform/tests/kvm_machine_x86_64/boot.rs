use crate::harness::*;

const LONG_MODE_GDT_GPA: u64 = 0x0500;
const LONG_MODE_PML4_GPA: u64 = 0x2000;
const LONG_MODE_PDPT_GPA: u64 = 0x3000;
const LONG_MODE_PD_GPA: u64 = 0x4000;
const LONG_MODE_STACK_TOP: u64 = 0x6000;

fn write_long_mode_tables(ram: &GuestRam) -> X86_64LongMode {
    const PTE_P: u64 = 1 << 0;
    const PTE_RW: u64 = 1 << 1;
    const PTE_PS: u64 = 1 << 7;

    let mut pml4 = [0u8; PAGE];
    pml4[0..8].copy_from_slice(&(LONG_MODE_PDPT_GPA | PTE_P | PTE_RW).to_le_bytes());
    ram.write(LONG_MODE_PML4_GPA, &pml4).expect("write pml4");

    let mut pdpt = [0u8; PAGE];
    pdpt[0..8].copy_from_slice(&(LONG_MODE_PD_GPA | PTE_P | PTE_RW).to_le_bytes());
    ram.write(LONG_MODE_PDPT_GPA, &pdpt).expect("write pdpt");

    let mut pd = [0u8; PAGE];
    for i in 0..512u64 {
        let entry = (i << 21) | PTE_P | PTE_RW | PTE_PS;
        let off = (i as usize) * 8;
        pd[off..off + 8].copy_from_slice(&entry.to_le_bytes());
    }
    ram.write(LONG_MODE_PD_GPA, &pd).expect("write pd");

    let gdt_entries: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
    let mut gdt = [0u8; 32];
    for (i, entry) in gdt_entries.iter().enumerate() {
        gdt[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_le_bytes());
    }
    ram.write(LONG_MODE_GDT_GPA, &gdt).expect("write gdt");

    X86_64LongMode {
        cr3: LONG_MODE_PML4_GPA,
        gdt_base: LONG_MODE_GDT_GPA,
        gdt_limit: (gdt.len() - 1) as u16,
        rsp: LONG_MODE_STACK_TOP,
    }
}

#[test]
fn machine_x86_64_long_mode_entry_runs_64_bit_code_with_rsi() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);

        let expected_imm: u64 = 0xfeed_face_cafe_babe;
        let expected_rsi: u64 = 0x1122_3344_5566_7788;
        let expected_stack_val: u64 = 0xdead_beef_1337_c0de;

        let code: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0x48, 0xb8, 0xbe, 0xba, 0xfe, 0xca, 0xce, 0xfa, 0xed,
            0xfe, // mov rax, 0xfeedfacecafebabe
            0x48, 0x89, 0x07, // mov [rdi], rax
            0x48, 0x89, 0x77, 0x08, // mov [rdi + 0x08], rsi
            0x8c, 0x4f, 0x10, // mov word ptr [rdi + 0x10], cs
            0x8c, 0x5f, 0x12, // mov word ptr [rdi + 0x12], ds
            0x8c, 0x57, 0x14, // mov word ptr [rdi + 0x14], ss
            0x8c, 0x47, 0x16, // mov word ptr [rdi + 0x16], es
            0xb8, 0x18, 0x00, 0x00, 0x00, // mov eax, 0x18
            0x8e, 0xc0, // mov es, ax
            0x9c, // pushfq
            0x58, // pop rax
            0x48, 0x89, 0x47, 0x28, // mov [rdi + 0x28], rax
            0x48, 0xbb, 0xde, 0xc0, 0x37, 0x13, 0xef, 0xbe, 0xad,
            0xde, // mov rbx, 0xdeadbeef1337c0de
            0x53, // push rbx
            0x48, 0x31, 0xdb, // xor rbx, rbx
            0x59, // pop rcx
            0x48, 0x89, 0x4f, 0x18, // mov [rdi + 0x18], rcx
            0x48, 0x89, 0x67, 0x20, // mov [rdi + 0x20], rsp
            0xb0, 0x5a, // mov al, 0x5a
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: expected_rsi,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        note("run".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        let mut buf8 = [0u8; 8];
        let mut buf2 = [0u8; 2];

        ram.read(0x0800, &mut buf8).expect("read imm");
        assert_eq!(u64::from_le_bytes(buf8), expected_imm);

        ram.read(0x0808, &mut buf8).expect("read rsi");
        assert_eq!(u64::from_le_bytes(buf8), expected_rsi);

        ram.read(0x0810, &mut buf2).expect("read cs");
        assert_eq!(u16::from_le_bytes(buf2), 0x10);

        ram.read(0x0812, &mut buf2).expect("read ds");
        assert_eq!(u16::from_le_bytes(buf2), 0x18);

        ram.read(0x0814, &mut buf2).expect("read ss");
        assert_eq!(u16::from_le_bytes(buf2), 0x18);

        ram.read(0x0816, &mut buf2).expect("read es");
        assert_eq!(u16::from_le_bytes(buf2), 0x18);

        ram.read(0x0818, &mut buf8).expect("read popped");
        assert_eq!(u64::from_le_bytes(buf8), expected_stack_val);

        ram.read(0x0820, &mut buf8).expect("read rsp");
        assert_eq!(u64::from_le_bytes(buf8), LONG_MODE_STACK_TOP);

        ram.read(0x0828, &mut buf8).expect("read rflags");
        let rflags = u64::from_le_bytes(buf8);
        assert_eq!(rflags & (1 << 9), 0, "RFLAGS.IF must be clear: {rflags:#x}");

        ram.read(LONG_MODE_STACK_TOP - 8, &mut buf8)
            .expect("read stack slot");
        assert_eq!(u64::from_le_bytes(buf8), expected_stack_val);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_long_mode_guest_survives_save_and_restore() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);

        let ram_base: u64 = 0x0000_0001_0000_0000;
        let reg_base: u64 = 0x0000_0002_0000_0000;
        ram.write(0x0800, &ram_base.to_le_bytes())
            .expect("write initial ram counter");
        ram.write(0x0808, &0u64.to_le_bytes())
            .expect("zero reg counter mirror");

        let code: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0x49, 0x89, 0xf0, // mov r8, rsi
            0x48, 0xff, 0x07, // inc qword ptr [rdi]
            0x49, 0xff, 0xc0, // inc r8
            0x4c, 0x89, 0x47, 0x08, // mov [rdi + 0x08], r8
            0x44, 0x89, 0xc0, // mov eax, r8d
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xef, // jmp 0x1008
        ];
        ram.write(0x1000, code).expect("ram.write code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: reg_base,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        let mut buf8 = [0u8; 8];
        note("run initial exits".into());
        for round in 1u64..=3 {
            assert_eq!(
                machine.vcpus[0].run().expect("run initial"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [round as u8, 0, 0, 0],
                }
            );
            ram.read(0x0800, &mut buf8).expect("read ram counter");
            assert_eq!(u64::from_le_bytes(buf8), ram_base + round);
            ram.read(0x0808, &mut buf8).expect("read reg counter");
            assert_eq!(u64::from_le_bytes(buf8), reg_base + round);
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

        note("restore and continue".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        for round in 4u64..=6 {
            assert_eq!(
                machine2.vcpus[0].run().expect("run restored"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [round as u8, 0, 0, 0],
                }
            );
            ram2.read(0x0800, &mut buf8)
                .expect("read restored ram counter");
            assert_eq!(u64::from_le_bytes(buf8), ram_base + round);
            ram2.read(0x0808, &mut buf8)
                .expect("read restored reg counter");
            assert_eq!(u64::from_le_bytes(buf8), reg_base + round);
        }

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_long_mode_entry_with_bad_tables_is_a_crash_not_a_hang() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let mut long_mode = write_long_mode_tables(&ram);
        long_mode.cr3 = 0x7000;
        ram.write(0x7000, &[0u8; PAGE]).expect("zero pml4 page");
        ram.write(0x1000, &[0xf4]).expect("write hlt"); // hlt

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        note("run".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::SystemEvent(SystemEvent::Crash)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_set_boot_state_long_mode_follows_the_same_rules() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);
        let code: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0xc6, 0x07, 0x01, // mov byte ptr [rdi], 0x01
            0xeb, 0xfe, // jmp $
        ];
        ram.write(0x1000, code).expect("ram.write code");

        let boot = X86_64BootState {
            rip: 0x1000,
            rsi: 0,
            long_mode: Some(long_mode),
        };
        X86_64::set_boot_state(&machine, &boot).expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            note("spawn spinning vcpu".into());
            let runner = s.spawn(|| machine.vcpus[0].run());

            note("wait for vcpu running".into());
            let mut entered = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut entered).expect("ram.read entered");
                if entered[0] == 1 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(entered[0], 1, "guest did not enter spinning loop");
            assert!(machine.vcpus[0].is_running());

            note("check set_boot_state refused while running".into());
            assert_eq!(
                X86_64::set_boot_state(&machine, &boot),
                Err(PlatformError::InvalidArgument)
            );

            note("kick vcpu".into());
            kicker.kick();
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Ok(VmExit::Interrupted)
            );
        });

        assert!(!machine.vcpus[0].is_running());
        assert!(machine.vcpus[0].has_run());
        assert_eq!(
            X86_64::set_boot_state(&machine, &boot),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_long_mode_refuses_cr3_outside_ram_or_unaligned() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let code: &[u8] = &[
            0xb0, 0x5a, // mov al, 0x5a
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        let expected_exit = VmExit::Pio {
            port: 0x80,
            size: 1,
            write: true,
            data: [0x5a, 0, 0, 0],
        };

        note("unaligned cr3 inside RAM".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code).expect("ram.write code");

            for bad_cr3 in [LONG_MODE_PML4_GPA + 1, LONG_MODE_PML4_GPA + 0xfff] {
                let mut bad = long_mode;
                bad.cr3 = bad_cr3;
                assert_eq!(
                    X86_64::set_boot_state(
                        &machine,
                        &X86_64BootState {
                            rip: 0x1000,
                            rsi: 0,
                            long_mode: Some(bad),
                        },
                    ),
                    Err(PlatformError::InvalidArgument)
                );
            }

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: Some(long_mode),
                },
            )
            .expect("valid set_boot_state after unaligned refusal");
            assert_eq!(machine.vcpus[0].run().expect("run"), expected_exit);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("aligned cr3 past end of RAM".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code).expect("ram.write code");

            for bad_cr3 in [(8 * PAGE) as u64, u64::MAX - (PAGE as u64 - 1)] {
                let mut bad = long_mode;
                bad.cr3 = bad_cr3;
                assert_eq!(
                    X86_64::set_boot_state(
                        &machine,
                        &X86_64BootState {
                            rip: 0x1000,
                            rsi: 0,
                            long_mode: Some(bad),
                        },
                    ),
                    Err(PlatformError::InvalidArgument)
                );
            }

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: Some(long_mode),
                },
            )
            .expect("valid set_boot_state after past-end refusal");
            assert_eq!(machine.vcpus[0].run().expect("run"), expected_exit);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("aligned cr3 in hole between two RAM slots".into());
        {
            let registry = Arc::new(BackingRegistry::new());
            let host = LinuxHost::with_registry(Arc::clone(&registry));
            let region0 = host.alloc_backing(8 * PAGE).expect("alloc slot 0");
            let region1 = host.alloc_backing(PAGE).expect("alloc slot 1");
            let ram0 = GuestRam::map(&registry, region0.id).expect("map slot 0");
            let ram1 = GuestRam::map(&registry, region1.id).expect("map slot 1");

            let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
                .expect("X86_64::build");
            machine
                .vm
                .set_ram(0, 0, &ram0, false)
                .expect("set_ram slot 0");
            machine
                .vm
                .set_ram(1, 0xa000, &ram1, false)
                .expect("set_ram slot 1");

            let long_mode = write_long_mode_tables(&ram0);
            ram0.write(0x1000, code).expect("ram0.write code");

            for bad_cr3 in [0x8000u64, 0x9000u64] {
                let mut bad = long_mode;
                bad.cr3 = bad_cr3;
                assert_eq!(
                    X86_64::set_boot_state(
                        &machine,
                        &X86_64BootState {
                            rip: 0x1000,
                            rsi: 0,
                            long_mode: Some(bad),
                        },
                    ),
                    Err(PlatformError::InvalidArgument)
                );
            }

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: Some(long_mode),
                },
            )
            .expect("valid set_boot_state after hole refusal");
            assert_eq!(machine.vcpus[0].run().expect("run"), expected_exit);

            drop(machine);
            drop(ram1);
            drop(ram0);
            host.release_region(region1.id).expect("release region1");
            host.release_region(region0.id).expect("release region0");
        }
    });
}

#[test]
fn machine_x86_64_set_boot_state_is_single_shot() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let expected_rsi: u64 = 0x1122_3344_5566_7788;
        let code64: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0x48, 0x89, 0x37, // mov [rdi], rsi
            0xb0, 0x64, // mov al, 0x64
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        let code16: &[u8] = &[
            0xbc, 0x00, 0x09, // mov sp, 0x0900
            0x06, // push es
            0x07, // pop es
            0xb0, 0x16, // mov al, 0x16
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        let alt_code: &[u8] = &[
            0xb0, 0x99, // mov al, 0x99
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];

        note("Some then None".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code64).expect("write code64");
            ram.write(0x1800, code16).expect("write code16");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: expected_rsi,
                    long_mode: Some(long_mode),
                },
            )
            .expect("first set_boot_state (Some)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1800,
                        rsi: 0,
                        long_mode: None,
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x64, 0, 0, 0],
                }
            );
            let mut buf8 = [0u8; 8];
            ram.read(0x0800, &mut buf8).expect("read rsi");
            assert_eq!(u64::from_le_bytes(buf8), expected_rsi);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("None then Some".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code64).expect("write code64");
            ram.write(0x1800, code16).expect("write code16");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1800,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("first set_boot_state (None)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1000,
                        rsi: expected_rsi,
                        long_mode: Some(long_mode),
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x16, 0, 0, 0],
                }
            );

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("None then None".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            ram.write(0x1800, code16).expect("write code16");
            ram.write(0x1900, alt_code).expect("write alt_code");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1800,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("first set_boot_state (None)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1900,
                        rsi: 0,
                        long_mode: None,
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x16, 0, 0, 0],
                }
            );

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("Some then Some".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code64).expect("write code64");
            ram.write(0x1900, alt_code).expect("write alt_code");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: expected_rsi,
                    long_mode: Some(long_mode),
                },
            )
            .expect("first set_boot_state (Some)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1900,
                        rsi: 0x9999,
                        long_mode: Some(long_mode),
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x64, 0, 0, 0],
                }
            );
            let mut buf8 = [0u8; 8];
            ram.read(0x0800, &mut buf8).expect("read rsi");
            assert_eq!(u64::from_le_bytes(buf8), expected_rsi);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }
    });
}

#[test]
fn machine_x86_64_long_mode_fault_loop_ends_on_kick() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);
        let unmapped_pdpt_entry: u64 = 0x4000_0000 | 0x3;
        ram.write(LONG_MODE_PML4_GPA, &unmapped_pdpt_entry.to_le_bytes())
            .expect("write unmapped pml4[0]");
        // out 0x80, al; hlt: a guest that runs at all comes back with a port exit.
        ram.write(0x1000, &[0xe6, 0x80, 0xf4]).expect("write code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        let kick_delay = Duration::from_millis(20);
        let returned_at = std::sync::OnceLock::<Instant>::new();
        let (kicked_at, exit) = std::thread::scope(|s| {
            note("spawn faulting vcpu".into());
            let runner = s.spawn(|| {
                let exit = machine.vcpus[0].run();
                let _ = returned_at.set(Instant::now());
                exit
            });
            let _kick_guard = KickOnDrop(kicker.clone());

            let start_deadline = Instant::now() + Duration::from_secs(5);
            while !machine.vcpus[0].has_run()
                && !runner.is_finished()
                && Instant::now() < start_deadline
            {
                std::thread::yield_now();
            }
            std::thread::sleep(kick_delay);

            note("kick faulting vcpu".into());
            let kicked_at = Instant::now();
            kicker.kick();
            (kicked_at, runner.join().expect("vcpu thread panicked"))
        });
        let returned_at = *returned_at
            .get()
            .expect("the vcpu thread records when run returned");
        assert!(
            machine.vcpus[0].has_run(),
            "the vcpu never reached KVM_RUN; run returned {exit:?}"
        );
        // Whether KVM keeps a vCPU in the kernel on page tables it cannot walk, or gives it back
        // to the monitor, is the host's. One outcome of the second kind is known and accepted:
        // `KVM_EXIT_INTERNAL_ERROR` with suberror 3 (`KVM_INTERNAL_ERROR_DELIVERY_EV`), seen on
        // Intel hosts running Linux 6.6. Any other return fails here.
        match exit {
            Ok(VmExit::Interrupted) => assert!(
                returned_at >= kicked_at,
                "the vcpu's run returned Interrupted {:?} before the kick",
                kicked_at - returned_at
            ),
            Ok(VmExit::InternalError(3)) => eprintln!(
                "skipping the kick check: this host's KVM gave the faulting vcpu back with \
                 internal error 3 instead of keeping it in the kernel"
            ),
            other => panic!("the faulting vcpu's run returned {other:?}"),
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_continues_the_tsc_from_its_saved_value() {
    const IA32_TSC: u32 = 0x0000_0010;
    // Far above what a fresh VM can reach during a test, and distinct per vCPU.
    const TARGET_TSC_0: u64 = 1u64 << 46;
    const TARGET_TSC_1: u64 = 2u64 << 46;
    // 10 GHz ceiling on x86-64 TSC rate plus 100 ms wall-time margin.
    const MAX_TSC_GHZ: u64 = 10;
    const BOUND_MARGIN_NS: u64 = 100_000_000;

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
        ram.write(0x0500, &[0u8; 32]).expect("zero scratch");

        let mut bsp_code = vec![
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
            0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI -> 0x2000)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
            0x0f, 0x30, // wrmsr
            0xbb, 0x00, 0x04, // mov bx, 0x0400
            0x4b, // dec bx
            0x75, 0xfd, // jnz $-1
            0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
            0x74, 0xe5, // jz send_sipi
        ];
        push_wrmsr(&mut bsp_code, IA32_TSC, TARGET_TSC_0);
        bsp_code.extend_from_slice(&[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0x0f, 0x31, // rdtsc
            0x66, 0xa3, 0x10, 0x05, // mov dword ptr [0x0510], eax
            0x66, 0x89, 0x16, 0x14, 0x05, // mov dword ptr [0x0514], edx
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ]);

        let mut ap_code = vec![
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
        ];
        push_wrmsr(&mut ap_code, IA32_TSC, TARGET_TSC_1);
        ap_code.extend_from_slice(&[
            0xb0, 0x11, // mov al, 0x11
            0xe6, 0x84, // out 0x84, al
            0x0f, 0x31, // rdtsc
            0x66, 0xa3, 0x18, 0x05, // mov dword ptr [0x0518], eax
            0x66, 0x89, 0x16, 0x1c, 0x05, // mov dword ptr [0x051c], edx
            0xb0, 0x12, // mov al, 0x12
            0xe6, 0x84, // out 0x84, al
            0xf4, // hlt
        ]);

        ram.write(0x1000, &bsp_code).expect("ram.write bsp");
        ram.write(0x2000, &ap_code).expect("ram.write ap");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run both vcpus to pre-save port exit".into());
        let abort = AtomicBool::new(false);
        let k0 = machine.vcpus[0].kicker();
        let k1 = machine.vcpus[1].kicker();
        struct AbortOnDrop<'a> {
            abort: &'a AtomicBool,
            kicker: Option<rvisor_kernel_platform::Kicker>,
        }
        impl Drop for AbortOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(kicker) = self.kicker.take() {
                    self.abort.store(true, Ordering::Release);
                    kicker.kick();
                }
            }
        }
        std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                let mut guard = AbortOnDrop {
                    abort: &abort,
                    kicker: Some(k1.clone()),
                };
                loop {
                    match machine.vcpus[0].run().expect("run vcpu 0") {
                        VmExit::Pio {
                            port: 0x80,
                            size: 1,
                            write: true,
                            data: [0x01, 0, 0, 0],
                        } => {
                            guard.kicker = None;
                            break;
                        }
                        VmExit::Interrupted if !abort.load(Ordering::Acquire) => continue,
                        other => panic!("unexpected vcpu 0 pre-save exit: {other:?}"),
                    }
                }
            });
            let t1 = s.spawn(|| {
                let mut guard = AbortOnDrop {
                    abort: &abort,
                    kicker: Some(k0.clone()),
                };
                loop {
                    match machine.vcpus[1].run().expect("run vcpu 1") {
                        VmExit::Pio {
                            port: 0x84,
                            size: 1,
                            write: true,
                            data: [0x11, 0, 0, 0],
                        } => {
                            guard.kicker = None;
                            break;
                        }
                        VmExit::Interrupted if !abort.load(Ordering::Acquire) => continue,
                        other => panic!("unexpected vcpu 1 pre-save exit: {other:?}"),
                    }
                }
            });
            t0.join().expect("vcpu 0 pre-save thread panicked");
            t1.join().expect("vcpu 1 pre-save thread panicked");
        });

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(machine.vcpus[1].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        let saved_tsc0 = saved_msr(&state, 0, IA32_TSC).expect("vcpu 0 IA32_TSC saved");
        let saved_tsc1 = saved_msr(&state, 1, IA32_TSC).expect("vcpu 1 IA32_TSC saved");
        assert!(
            saved_tsc0 >= TARGET_TSC_0,
            "vcpu 0 saved TSC below programmed value: {saved_tsc0} < {TARGET_TSC_0}"
        );
        assert!(
            saved_tsc1 >= TARGET_TSC_1,
            "vcpu 1 saved TSC below programmed value: {saved_tsc1} < {TARGET_TSC_1}"
        );
        assert!(
            saved_tsc1 >= saved_tsc0 + (1u64 << 45),
            "vcpu TSCs did not stay distinct before save: vcpu0={saved_tsc0}, vcpu1={saved_tsc1}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into fresh machine and read rdtsc".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        let before_restore = Instant::now();
        X86_64::restore(&machine2, &state).expect("restore");

        let (elapsed0, elapsed1) = std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                loop {
                    match machine2.vcpus[0].run().expect("run restored vcpu 0") {
                        VmExit::Pio {
                            port: 0x80,
                            size: 1,
                            write: true,
                            data: [0x02, 0, 0, 0],
                        } => return before_restore.elapsed(),
                        VmExit::Interrupted => continue,
                        other => panic!("unexpected vcpu 0 post-restore exit: {other:?}"),
                    }
                }
            });
            let t1 = s.spawn(|| {
                loop {
                    match machine2.vcpus[1].run().expect("run restored vcpu 1") {
                        VmExit::Pio {
                            port: 0x84,
                            size: 1,
                            write: true,
                            data: [0x12, 0, 0, 0],
                        } => return before_restore.elapsed(),
                        VmExit::Interrupted => continue,
                        other => panic!("unexpected vcpu 1 post-restore exit: {other:?}"),
                    }
                }
            });
            (
                t0.join().expect("vcpu 0 post-restore thread panicked"),
                t1.join().expect("vcpu 1 post-restore thread panicked"),
            )
        });

        let mut buf0 = [0u8; 8];
        let mut buf1 = [0u8; 8];
        ram2.read(0x0510, &mut buf0).expect("read vcpu 0 rdtsc");
        ram2.read(0x0518, &mut buf1).expect("read vcpu 1 rdtsc");
        let observed0 = u64::from_le_bytes(buf0);
        let observed1 = u64::from_le_bytes(buf1);

        for (vcpu, saved, observed, elapsed) in [
            (0usize, saved_tsc0, observed0, elapsed0),
            (1usize, saved_tsc1, observed1, elapsed1),
        ] {
            assert!(
                observed >= saved,
                "vcpu {vcpu} TSC moved backwards after restore: observed={observed} < saved={saved}"
            );
            let delta = observed - saved;
            let elapsed_ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            let max_delta = elapsed_ns
                .saturating_add(BOUND_MARGIN_NS)
                .saturating_mul(MAX_TSC_GHZ);
            assert!(
                delta <= max_delta,
                "vcpu {vcpu} TSC jumped by {delta} ticks (saved={saved}, observed={observed}, elapsed={elapsed:?}, bound={max_delta})"
            );
        }

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}
