use crate::harness::*;

#[test]
fn machine_x86_64_save_after_a_port_write_exit_resumes_after_the_instruction() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x11, // mov al, 0x11
            0xe6, 0x80, // out 0x80, al
            0xb0, 0x22, // mov al, 0x22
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

        note("run first pio".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x11, 0, 0, 0],
            }
        );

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

        note("restore and resume".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x22, 0, 0, 0],
            }
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_after_an_mmio_write_exit_resumes_after_the_instruction() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x80, 0x3c, // mov byte ptr [0x8000], 0x3c
            0xb0, 0x44, // mov al, 0x44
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

        note("run mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: 0x8000,
                len: 1,
                write: true,
                data: [0x3c, 0, 0, 0, 0, 0, 0, 0],
            }
        );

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

        note("restore and resume".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x44, 0, 0, 0],
            }
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_refuses_an_unanswered_read() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xe4, 0x60, // in al, 0x60
            0xe6, 0x80, // out 0x80, al
            0xa0, 0x00, 0x90, // mov al, byte ptr [0x9000]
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

        note("pio read".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run pio in"),
            VmExit::Pio {
                port: 0x60,
                size: 1,
                write: false,
                data: [0; 4],
            }
        );
        assert_eq!(
            machine.vcpus[0].settle(),
            Err(PlatformError::InvalidArgument)
        );
        let mut ignored_state = Vec::new();
        assert_eq!(
            X86_64::save(&machine, &mut ignored_state),
            Err(PlatformError::InvalidArgument)
        );
        assert!(ignored_state.is_empty());

        machine.vcpus[0]
            .complete_read(&[0x5a])
            .expect("complete pio read");
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(
            machine.vcpus[0].run().expect("run pio out"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        note("mmio read".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run mmio read"),
            VmExit::Mmio {
                addr: 0x9000,
                len: 1,
                write: false,
                data: [0; 8],
            }
        );
        assert_eq!(
            machine.vcpus[0].settle(),
            Err(PlatformError::InvalidArgument)
        );
        machine.vcpus[0]
            .complete_read(&[0xa5])
            .expect("complete mmio read");
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save after settled mmio read");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore after settled mmio read".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0xa5, 0, 0, 0],
            }
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_refuses_an_unsettled_vcpu() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xb0, 0x02, // mov al, 0x02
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

        note("unrun vcpu is settled already".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let mut initial_state = Vec::new();
        X86_64::save(&machine, &mut initial_state).expect("save before first run");
        assert!(!initial_state.is_empty());

        note("run clears settled mark".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        let mut refused = vec![0xaa];
        assert_eq!(
            X86_64::save(&machine, &mut refused),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(refused, vec![0xaa]);

        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let mut settled_state = Vec::new();
        X86_64::save(&machine, &mut settled_state).expect("save after settle");
        assert!(!settled_state.is_empty());

        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );
        let mut refused2 = Vec::new();
        assert_eq!(
            X86_64::save(&machine, &mut refused2),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_keeps_a_pending_kick() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x11, // mov al, 0x11
            0xe6, 0x80, // out 0x80, al
            0xb0, 0x22, // mov al, 0x22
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

        note("run 1".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x11, 0, 0, 0],
            }
        );

        note("kick then settle".into());
        let kicker = machine.vcpus[0].kicker();
        kicker.kick();
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("run observes pending kick then resumes".into());
        assert_eq!(machine.vcpus[0].run(), Ok(VmExit::Interrupted));
        assert_eq!(
            machine.vcpus[0].run().expect("run after kick"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x22, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_continues_a_counting_guest() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0500, &[0u8; 4]).expect("zero counter");
        let code: &[u8] = &[
            0x66, 0xff, 0x06, 0x00, 0x05, // inc dword ptr [0x0500]
            0x66, 0xa1, 0x00, 0x05, // mov eax, dword ptr [0x0500]
            0xa9, 0xff, 0xff, // test ax, 0xffff
            0x75, 0xf2, // jnz 0x1000
            0x66, 0xc1, 0xe8, 0x10, // shr eax, 16
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xea, // jmp 0x1000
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

        note("run initial exits".into());
        let mut last_byte = 0u8;
        for expected in 1u8..=3 {
            let exit = machine.vcpus[0].run().expect("run initial");
            assert_eq!(
                exit,
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [expected, 0, 0, 0],
                }
            );
            last_byte = expected;
        }

        note("kick while counting".into());
        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(5));
                kicker.kick();
            });
            loop {
                match machine.vcpus[0].run().expect("run until kick") {
                    VmExit::Pio {
                        port: 0x80,
                        size: 1,
                        write: true,
                        data,
                    } => {
                        assert_eq!(data[0], last_byte.wrapping_add(1));
                        last_byte = data[0];
                    }
                    VmExit::Interrupted => break,
                    other => panic!("unexpected exit while waiting for kick: {other:?}"),
                }
            }
        });

        note("settle and save".into());
        loop {
            match machine.vcpus[0].settle().expect("settle") {
                None => break,
                Some(VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data,
                }) => {
                    assert_eq!(data[0], last_byte.wrapping_add(1));
                    last_byte = data[0];
                }
                Some(other) => panic!("unexpected settle exit: {other:?}"),
            }
        }
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut ctr_bytes = [0u8; 4];
        ram.read(0x0500, &mut ctr_bytes).expect("read counter");
        let counter_at_save = u32::from_le_bytes(ctr_bytes);
        assert!(counter_at_save >= 3 * 65_536);

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and continue counting".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        let exit1 = machine2.vcpus[0].run().expect("run restored 1");
        let expected1 = last_byte.wrapping_add(1);
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [expected1, 0, 0, 0],
            }
        );
        ram2.read(0x0500, &mut ctr_bytes)
            .expect("read counter after 1");
        let counter_after_1 = u32::from_le_bytes(ctr_bytes);
        assert!(
            counter_after_1 >= counter_at_save,
            "counter moved backwards: {counter_after_1} < {counter_at_save}"
        );

        let exit2 = machine2.vcpus[0].run().expect("run restored 2");
        let expected2 = expected1.wrapping_add(1);
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [expected2, 0, 0, 0],
            }
        );
        ram2.read(0x0500, &mut ctr_bytes)
            .expect("read counter after 2");
        let counter_after_2 = u32::from_le_bytes(ctr_bytes);
        assert!(
            counter_after_2 > counter_at_save && counter_after_2 > counter_after_1,
            "counter did not advance: save={counter_at_save} after1={counter_after_1} after2={counter_after_2}"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_vector_registers() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let mut pattern = [0u8; 128];
        for (i, byte) in pattern.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(37).wrapping_add(0x13);
        }
        ram.write(0x0600, &pattern).expect("ram.write xmm pattern");
        ram.write(0x0700, &[0u8; 128]).expect("zero xmm output");

        let code: &[u8] = &[
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x25, 0xfb, 0xff, // and ax, 0xfffb (clear CR0.EM)
            0x0d, 0x02, 0x00, // or ax, 0x0002 (set CR0.MP)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0x0f, 0x20, 0xe0, // mov eax, cr4
            0x0d, 0x00, 0x06, // or ax, 0x0600 (set CR4.OSFXSR | CR4.OSXMMEXCPT)
            0x0f, 0x22, 0xe0, // mov cr4, eax
            0x0f, 0x28, 0x06, 0x00, 0x06, // movaps xmm0, [0x0600]
            0x0f, 0x28, 0x0e, 0x10, 0x06, // movaps xmm1, [0x0610]
            0x0f, 0x28, 0x16, 0x20, 0x06, // movaps xmm2, [0x0620]
            0x0f, 0x28, 0x1e, 0x30, 0x06, // movaps xmm3, [0x0630]
            0x0f, 0x28, 0x26, 0x40, 0x06, // movaps xmm4, [0x0640]
            0x0f, 0x28, 0x2e, 0x50, 0x06, // movaps xmm5, [0x0650]
            0x0f, 0x28, 0x36, 0x60, 0x06, // movaps xmm6, [0x0660]
            0x0f, 0x28, 0x3e, 0x70, 0x06, // movaps xmm7, [0x0670]
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0x0f, 0x29, 0x06, 0x00, 0x07, // movaps [0x0700], xmm0
            0x0f, 0x29, 0x0e, 0x10, 0x07, // movaps [0x0710], xmm1
            0x0f, 0x29, 0x16, 0x20, 0x07, // movaps [0x0720], xmm2
            0x0f, 0x29, 0x1e, 0x30, 0x07, // movaps [0x0730], xmm3
            0x0f, 0x29, 0x26, 0x40, 0x07, // movaps [0x0740], xmm4
            0x0f, 0x29, 0x2e, 0x50, 0x07, // movaps [0x0750], xmm5
            0x0f, 0x29, 0x36, 0x60, 0x07, // movaps [0x0760], xmm6
            0x0f, 0x29, 0x3e, 0x70, 0x07, // movaps [0x0770], xmm7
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

        note("load xmm0..xmm7 and save".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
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
        let mut state1 = Vec::new();
        X86_64::save(&machine, &mut state1).expect("save 1");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and re-save".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state1).expect("restore");

        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save 2");

        let secs1 = split_state_sections(&state1);
        let secs2 = split_state_sections(&state2);
        // Section 10: config(0), clock(1), pit2(2), irqchip(3..=5), mp(6), regs(7), sregs(8), xcrs(9), xsave(10).
        let xsave1 = secs1[10].1;
        let xsave2 = secs2[10].1;
        assert_eq!(xsave1.len(), xsave2.len());
        assert!(xsave1.len() >= 512);
        assert_eq!(&xsave1[..512], &xsave2[..512]);
        assert_eq!(&xsave2[160..288], &pattern);

        note("resume and store xmm0..xmm7 back to ram".into());
        assert_eq!(
            machine2.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );
        let mut readback = [0u8; 128];
        ram2.read(0x0700, &mut readback)
            .expect("readback xmm pattern");
        assert_eq!(readback, pattern);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_a_pending_timer_interrupt_source() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0802, &[0u8]).expect("zero tick counter");

        // Handler at 0x1200 for vector 0x20 (IRQ 0 from PIT channel 0).
        let isr: &[u8] = &[
            0xb0, 0x20, // mov al, 0x20 (EOI)
            0xe6, 0x20, // out 0x20, al (master PIC command)
            0xfe, 0x06, 0x02, 0x08, // inc byte ptr [0x0802]
            0xa0, 0x02, 0x08, // mov al, byte ptr [0x0802]
            0xe6, 0x80, // out 0x80, al
            0xcf, // iret
        ];
        ram.write(0x1200, isr).expect("ram.write isr");

        // Program master & slave 8259 PICs, install IVT[0x20], program PIT
        // channel 0 in mode 2 (~5ms period, reload 5966 = 0x174e), then halt in a loop.
        let code: &[u8] = &[
            0xbc, 0xf0, 0x0f, // mov sp, 0x0ff0
            0xb0, 0x11, // mov al, 0x11 (ICW1: init + ICW4)
            0xe6, 0x20, // out 0x20, al
            0xe6, 0xa0, // out 0xa0, al
            0xb0, 0x20, // mov al, 0x20 (ICW2: master base 0x20)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x28, // mov al, 0x28 (ICW2: slave base 0x28)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x04, // mov al, 0x04 (ICW3: slave on IRQ2)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x02, // mov al, 0x02 (ICW3: slave cascade id 2)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x01, // mov al, 0x01 (ICW4: 8086 mode)
            0xe6, 0x21, // out 0x21, al
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0xfe, // mov al, 0xfe (OCW1: unmask IRQ0 only)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0xff, // mov al, 0xff (OCW1: mask slave)
            0xe6, 0xa1, // out 0xa1, al
            0xc7, 0x06, 0x80, 0x00, 0x00,
            0x12, // mov word ptr [0x0080], 0x1200 (IVT[0x20].ip)
            0xc7, 0x06, 0x82, 0x00, 0x00,
            0x00, // mov word ptr [0x0082], 0x0000 (IVT[0x20].cs)
            0xb0, 0x34, // mov al, 0x34 (PIT ch0, lo/hi, mode 2, binary)
            0xe6, 0x43, // out 0x43, al
            0xb0, 0x4e, // mov al, 0x4e (reload low byte)
            0xe6, 0x40, // out 0x40, al
            0xb0, 0x17, // mov al, 0x17 (reload high byte)
            0xe6, 0x40, // out 0x40, al
            0xfb, // sti
            0xf4, // hlt
            0xeb, 0xfd, // jmp $-1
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

        note("wait for initial timer ticks".into());
        for expected in 1u8..=2 {
            assert_eq!(
                machine.vcpus[0].run().expect("run before save"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [expected, 0, 0, 0],
                }
            );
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

        note("restore and wait for three more timer ticks".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        for expected in 3u8..=5 {
            assert_eq!(
                machine2.vcpus[0].run().expect("run after restore"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [expected, 0, 0, 0],
                }
            );
        }

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_an_armed_tsc_deadline_timer() {
    const IA32_TSC_DEADLINE: u32 = 0x6e0;
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // Switch the LAPIC to x2APIC, enable it, put its timer in TSC-deadline
        // mode and arm it 2^40 ticks ahead, far beyond the life of this test.
        let code: &[u8] = &[
            0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b (IA32_APICBASE)
            0x0f, 0x32, // rdmsr
            0x66, 0x0d, 0x00, 0x04, 0x00, 0x00, // or eax, 0x400 (x2APIC enable)
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f (spurious vector)
            0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff (software enable)
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x32, 0x08, 0x00, 0x00, // mov ecx, 0x832 (LVT timer)
            0x66, 0xb8, 0xef, 0x00, 0x04,
            0x00, // mov eax, 0x400ef (TSC-deadline, vector 0xef)
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x0f, 0x31, // rdtsc
            0x66, 0x81, 0xc2, 0x00, 0x01, 0x00, 0x00, // add edx, 0x100
            0x66, 0xb9, 0xe0, 0x06, 0x00, 0x00, // mov ecx, 0x6e0 (IA32_TSC_DEADLINE)
            0x0f, 0x30, // wrmsr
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

        note("run until the timer is armed".into());
        assert!(matches!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                write: true,
                ..
            }
        ));

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);
        let deadline = saved_msr(&state, 0, IA32_TSC_DEADLINE).expect("IA32_TSC_DEADLINE is saved");
        assert_ne!(deadline, 0, "the guest could not arm a TSC-deadline timer");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and save again".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save restored");
        assert_eq!(saved_msr(&state2, 0, IA32_TSC_DEADLINE), Some(deadline));

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_a_machine_that_has_run() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("save clean state".into());
        let (host1, region1, ram1, machine1) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let mut state = Vec::new();
        X86_64::save(&machine1, &mut state).expect("save");
        drop(machine1);
        drop(ram1);
        host1.release_region(region1.id).expect("release_region");

        note("run destination machine once".into());
        let (host2, region2, ram2, machine2) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram2.write(0x1000, code).expect("ram2.write");
        X86_64::set_boot_state(
            &machine2,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");
        let _ = machine2.vcpus[0].run().expect("run");
        assert_eq!(machine2.vcpus[0].settle(), Ok(None));
        assert!(machine2.vcpus[0].has_run());

        assert_eq!(
            X86_64::restore(&machine2, &state),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_a_different_vcpu_count() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build 1-vcpu and 2-vcpu machines".into());
        let m1 =
            X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).expect("build 1");
        let m2 = X86_64::build(
            &kvm,
            &X86_64VmConfig::default(),
            &[X86_64VcpuConfig, X86_64VcpuConfig],
        )
        .expect("build 2");

        let mut s1 = Vec::new();
        X86_64::save(&m1, &mut s1).expect("save 1");
        let mut s2 = Vec::new();
        X86_64::save(&m2, &mut s2).expect("save 2");

        assert_eq!(
            X86_64::restore(&m2, &s1),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            X86_64::restore(&m1, &s2),
            Err(PlatformError::InvalidArgument)
        );
    });
}

#[test]
fn machine_x86_64_save_refuses_a_running_vcpu() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01
            0xeb, 0xfe, // jmp $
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

        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            note("spawn runner".into());
            let runner = s.spawn(|| machine.vcpus[0].run());

            let mut entered = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut entered).expect("ram.read");
                if entered[0] == 1 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(entered[0], 1);
            assert!(machine.vcpus[0].is_running());

            note("check flush, settle, and save refused while running".into());
            assert_eq!(
                X86_64::flush_to_guest_ram(&machine),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].settle(),
                Err(PlatformError::InvalidArgument)
            );
            let mut state = Vec::new();
            assert_eq!(
                X86_64::save(&machine, &mut state),
                Err(PlatformError::InvalidArgument)
            );
            assert!(state.is_empty());

            kicker.kick();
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

#[test]
fn machine_x86_64_restore_refuses_malformed_state() {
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

        note("check empty and partial magic".into());
        for trunc in 0..8 {
            assert_eq!(
                X86_64::restore(&dest, &state[..trunc]),
                Err(PlatformError::InvalidArgument),
                "truncation at {trunc} should fail"
            );
        }

        note("check wrong magic".into());
        let mut wrong_magic = state.clone();
        wrong_magic[..8].copy_from_slice(b"RVVX0001");
        assert_eq!(
            X86_64::restore(&dest, &wrong_magic),
            Err(PlatformError::InvalidArgument)
        );
        wrong_magic[..8].copy_from_slice(b"BADMAGIC");
        assert_eq!(
            X86_64::restore(&dest, &wrong_magic),
            Err(PlatformError::InvalidArgument)
        );

        note("check truncation at every section boundary and one byte in".into());
        let sections = split_state_sections(&state);
        assert_eq!(sections.len(), 1 + 5 + 9 + 1);
        for &(boundary, payload) in &sections {
            assert_eq!(
                X86_64::restore(&dest, &state[..boundary]),
                Err(PlatformError::InvalidArgument),
                "truncation at section boundary {boundary} should fail"
            );
            assert_eq!(
                X86_64::restore(&dest, &state[..boundary + 1]),
                Err(PlatformError::InvalidArgument),
                "truncation mid-length at {boundary} should fail"
            );
            assert_eq!(
                X86_64::restore(&dest, &state[..boundary + 4]),
                Err(PlatformError::InvalidArgument),
                "truncation at empty payload {boundary} should fail"
            );
            if !payload.is_empty() {
                assert_eq!(
                    X86_64::restore(&dest, &state[..boundary + 5]),
                    Err(PlatformError::InvalidArgument),
                    "truncation 1 byte into section at {boundary} should fail"
                );
            }

            let mut oversized = state.clone();
            let bad_len = (payload.len() as u32).saturating_add(1);
            oversized[boundary..boundary + 4].copy_from_slice(&bad_len.to_le_bytes());
            assert_eq!(
                X86_64::restore(&dest, &oversized),
                Err(PlatformError::InvalidArgument),
                "oversized length at section {boundary} should fail"
            );
        }

        note("check trailing bytes".into());
        let mut trailing = state.clone();
        trailing.push(0);
        assert_eq!(
            X86_64::restore(&dest, &trailing),
            Err(PlatformError::InvalidArgument)
        );

        note("valid restore still succeeds on untouched destination".into());
        X86_64::restore(&dest, &state).expect("valid restore after refused attempts");
    });
}
