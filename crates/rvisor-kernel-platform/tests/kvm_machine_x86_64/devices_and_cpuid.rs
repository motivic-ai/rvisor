use crate::harness::*;

#[test]
fn machine_x86_64_port_write_exits_with_port_and_data() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // Zero-limit IDTR at 0x0900 triggers a triple fault (`KVM_EXIT_SHUTDOWN`)
        // on `int 3`; with an in-kernel IRQCHIP, `hlt` blocks in KVM instead of
        // returning `KVM_EXIT_HLT`.
        ram.write(0x0900, &[0u8; 6]).expect("ram.write idtr");
        let code: &[u8] = &[
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb0, 0x41, // mov al, 0x41
            0xee, // out dx, al
            0x0f, 0x01, 0x1e, 0x00, 0x09, // lidt [0x0900]
            0xcc, // int 3 (triple fault -> Crash)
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

        note("run pio".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x3f8,
                size: 1,
                write: true,
                data: [0x41, 0, 0, 0],
            }
        );

        note("run crash".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(exit2, VmExit::SystemEvent(SystemEvent::Crash));

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_port_input_is_completed_by_the_monitor() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xe4, 0x60, // in al, 0x60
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

        note("run pio in".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x60,
                size: 1,
                write: false,
                data: [0; 4],
            }
        );

        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
        assert_eq!(
            machine.vcpus[0].complete_read(&[]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a, 0x00]),
            Err(PlatformError::InvalidArgument)
        );

        machine.vcpus[0]
            .complete_read(&[0x5a])
            .expect("complete_read");
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a]),
            Err(PlatformError::InvalidArgument)
        );

        note("run pio out".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_mmio_write_and_read_round_trip() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x80, 0x3c, // mov byte ptr [0x8000], 0x3c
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

        note("run mmio write".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Mmio {
                addr: 0x8000,
                len: 1,
                write: true,
                data: [0x3c, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("run mmio read".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Mmio {
                addr: 0x9000,
                len: 1,
                write: false,
                data: [0; 8],
            }
        );

        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a, 0x00]),
            Err(PlatformError::InvalidArgument)
        );
        machine.vcpus[0]
            .complete_read(&[0x5a])
            .expect("complete_read");
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a]),
            Err(PlatformError::InvalidArgument)
        );

        note("run pio".into());
        let exit3 = machine.vcpus[0].run().expect("run 3");
        assert_eq!(
            exit3,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_ioeventfd_signals_without_an_exit() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let notify = new_eventfd(true);
        machine
            .vm
            .ioeventfd(0x8000, 1, notify.as_fd())
            .expect("vm.ioeventfd");

        // Zero-limit IDTR at 0x0900 triggers a triple fault (`KVM_EXIT_SHUTDOWN`)
        // on `int 3` after the MMIO write; with an in-kernel IRQCHIP, `hlt`
        // blocks in KVM instead of returning `KVM_EXIT_HLT`.
        ram.write(0x0900, &[0u8; 6]).expect("ram.write idtr");
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x80, 0x01, // mov byte ptr [0x8000], 0x01
            0x0f, 0x01, 0x1e, 0x00, 0x09, // lidt [0x0900]
            0xcc, // int 3 (triple fault -> Crash)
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

        note("run".into());
        let exit = machine.vcpus[0].run().expect("run");
        assert_eq!(exit, VmExit::SystemEvent(SystemEvent::Crash));

        let mut file = File::from(notify);
        let mut count_bytes = [0u8; 8];
        file.read_exact(&mut count_bytes)
            .expect("read ioeventfd counter");
        assert_eq!(u64::from_ne_bytes(count_bytes), 1);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_irqfd_wakes_a_halted_guest() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let line = X86_64::irq_line(&machine.irqchip, 0).expect("irq_line(0)");
        assert_eq!(line, 5);
        assert_eq!(X86_64::irq_line(&machine.irqchip, 1), Some(6));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 2), Some(7));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 3), Some(9));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 4), Some(10));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 5), Some(11));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 6), None);
        assert_eq!(X86_64::irq_line(&machine.irqchip, u32::MAX), None);

        let trigger = new_eventfd(false);
        machine.vm.irqfd(line, trigger.as_fd()).expect("vm.irqfd");

        // Handler at 0x1200 for vector 0x25 (IRQ 5).
        let isr: &[u8] = &[
            0xb0, 0x99, // mov al, 0x99
            0xe6, 0x80, // out 0x80, al
            0xcf, // iret
        ];
        ram.write(0x1200, isr).expect("ram.write isr");

        // Guest setup at 0x1000: program master & slave 8259 PICs, install IVT
        // vector 0x25 at 0x0094..0x0098, signal ready at 0x0800, then sti; hlt.
        let code: &[u8] = &[
            0xbc, 0xf0, 0x0f, // mov sp, 0x0ff0
            0xb0, 0x11, // mov al, 0x11 (ICW1: init + ICW4)
            0xe6, 0x20, // out 0x20, al (master PIC command)
            0xe6, 0xa0, // out 0xa0, al (slave PIC command)
            0xb0, 0x20, // mov al, 0x20 (ICW2: master base 0x20)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x28, // mov al, 0x28 (ICW2: slave base 0x28)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x04, // mov al, 0x04 (ICW3: master slave on IRQ2)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x02, // mov al, 0x02 (ICW3: slave cascade identity 2)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x01, // mov al, 0x01 (ICW4: 8086 mode)
            0xe6, 0x21, // out 0x21, al
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x00, // mov al, 0x00 (OCW1: unmask all lines)
            0xe6, 0x21, // out 0x21, al
            0xe6, 0xa1, // out 0xa1, al
            0xc7, 0x06, 0x94, 0x00, 0x00,
            0x12, // mov word ptr [0x0094], 0x1200 (IVT[0x25].ip)
            0xc7, 0x06, 0x96, 0x00, 0x00,
            0x00, // mov word ptr [0x0096], 0x0000 (IVT[0x25].cs)
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01 (ready marker)
            0xfb, // sti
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

        let mut trigger_file = File::from(trigger);
        let exit = std::thread::scope(|s| {
            note("spawn vcpu".into());
            let vcpu_thread = s.spawn(|| machine.vcpus[0].run());

            note("wait for guest ready".into());
            let mut ready = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut ready).expect("ram.read ready");
                if ready[0] == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(ready[0], 1, "guest did not reach sti; hlt");
            // Let the vCPU execute `sti; hlt` and block in KVM_RUN.
            std::thread::sleep(Duration::from_millis(5));

            note("trigger irqfd".into());
            trigger_file
                .write_all(&1u64.to_ne_bytes())
                .expect("write irqfd");

            note("join vcpu".into());
            vcpu_thread
                .join()
                .expect("vcpu thread panicked")
                .expect("run")
        });
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x99, 0, 0, 0],
            }
        );

        drop(trigger_file);
        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_kick_interrupts_a_spinning_guest() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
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

        note("kick 1 while spinning".into());
        let exit1 = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                kicker.kick();
            });
            machine.vcpus[0].run().expect("run 1")
        });
        assert_eq!(exit1, VmExit::Interrupted);

        note("kick 2 before run".into());
        kicker.kick();
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(exit2, VmExit::Interrupted);

        note("kick 3 while spinning again".into());
        let kick_delay = Duration::from_millis(20);
        let (exit3, elapsed) = std::thread::scope(|s| {
            let start = Instant::now();
            s.spawn(|| {
                std::thread::sleep(kick_delay);
                kicker.kick();
            });
            let exit = machine.vcpus[0].run().expect("run 3");
            let elapsed = start.elapsed();
            (exit, elapsed)
        });
        assert_eq!(exit3, VmExit::Interrupted);
        assert!(
            elapsed >= kick_delay / 2,
            "expected run 3 to enter guest and wait for kick 3, returned after {elapsed:?}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_second_concurrent_run_is_refused() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        assert!(!machine.vcpus[0].is_running());
        assert!(!machine.vcpus[0].has_run());

        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01
            0xeb, 0xfe, // jmp $
        ];
        ram.write(0x1000, code).expect("ram.write");
        let boot = X86_64BootState {
            rip: 0x1000,
            rsi: 0,
            long_mode: None,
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

            note("check concurrent run and set_boot_state".into());
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
            assert_eq!(
                X86_64::set_boot_state(&machine, &boot),
                Err(PlatformError::InvalidArgument)
            );

            note("kick first run".into());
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
fn machine_x86_64_guest_ram_outlives_the_callers_handle() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0500, &[0x20]).expect("ram.write initial data");
        let code: &[u8] = &[
            0xa0, 0x00, 0x05, // mov al, byte ptr [0x0500]
            0x04, 0x17, // add al, 0x17
            0xa2, 0x01, 0x05, // mov byte ptr [0x0501], al
            0x30, 0xc0, // xor al, al
            0xa0, 0x01, 0x05, // mov al, byte ptr [0x0501]
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        drop(ram);

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run".into());
        let exit = machine.vcpus[0].run().expect("run");
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x37, 0, 0, 0],
            }
        );

        drop(machine);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_build_rejects_invalid_vcpu_count() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    assert_eq!(
        X86_64::build(&kvm, &X86_64VmConfig::default(), &[]).err(),
        Some(PlatformError::InvalidArgument)
    );
    let too_many = vec![X86_64VcpuConfig; 256];
    assert_eq!(
        X86_64::build(&kvm, &X86_64VmConfig::default(), &too_many).err(),
        Some(PlatformError::InvalidArgument)
    );
}

#[test]
fn guest_ram_rejects_out_of_range_access() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(2 * PAGE).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

    let len = ram.len();
    assert_eq!(len, (2 * PAGE) as u64);
    assert!(!ram.is_empty());

    let mut one = [0u8; 1];
    let mut two = [0u8; 2];
    assert_eq!(ram.read(len, &mut one), Err(PlatformError::InvalidArgument));
    assert_eq!(ram.write(len, &[0xaa]), Err(PlatformError::InvalidArgument));
    assert_eq!(
        ram.read(len - 1, &mut two),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.write(len - 1, &[0xaa, 0xbb]),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.read(u64::MAX, &mut one),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.write(u64::MAX, &[0xaa]),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.read(u64::MAX, &mut []),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.write(u64::MAX, &[]),
        Err(PlatformError::InvalidArgument)
    );

    let payload = b"rvisor-guest-ram-round-trip";
    ram.write(0x123, payload).expect("write in range");
    let mut readback = vec![0u8; payload.len()];
    ram.read(0x123, &mut readback).expect("read in range");
    assert_eq!(&readback, payload);

    let tail = [0xde, 0xad, 0xbe, 0xef];
    ram.write(len - 4, &tail).expect("write tail");
    let mut tail_read = [0u8; 4];
    ram.read(len - 4, &mut tail_read).expect("read tail");
    assert_eq!(tail_read, tail);

    drop(ram);
    host.release_region(region.id).expect("release_region");
}

#[test]
fn machine_x86_64_builds_two_vcpus_and_boots_only_the_first() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(2 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(
            &kvm,
            &X86_64VmConfig::default(),
            &[X86_64VcpuConfig, X86_64VcpuConfig],
        )
        .expect("X86_64::build");
        assert_eq!(machine.vcpus.len(), 2);
        assert_eq!(machine.vcpus[0].index(), 0);
        assert_eq!(machine.vcpus[1].index(), 1);
        assert_eq!(
            machine.config,
            (
                X86_64VmConfig::default(),
                vec![X86_64VcpuConfig, X86_64VcpuConfig]
            )
        );
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");

        let code: &[u8] = &[
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb0, 0x42, // mov al, 0x42
            0xee, // out dx, al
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
        assert!(!machine.vcpus[0].has_run());
        assert!(!machine.vcpus[1].has_run());

        note("run vcpu 0".into());
        let exit = machine.vcpus[0].run().expect("run vcpu 0");
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x3f8,
                size: 1,
                write: true,
                data: [0x42, 0, 0, 0],
            }
        );
        assert!(machine.vcpus[0].has_run());
        assert!(!machine.vcpus[1].has_run());

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_read_only_ram_turns_guest_writes_into_mmio_exits() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let rw_region = host.alloc_backing(2 * PAGE).expect("alloc rw backing");
        let ro_region = host.alloc_backing(PAGE).expect("alloc ro backing");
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
            .expect("set_ram slot 1 read-only");

        ro_ram.write(0, &[0x5c]).expect("ro_ram.write");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, byte ptr [0x4000]
            0xe6, 0x80, // out 0x80, al
            0xc6, 0x06, 0x00, 0x40, 0x99, // mov byte ptr [0x4000], 0x99
        ];
        rw_ram.write(0x1000, code).expect("rw_ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run read".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5c, 0, 0, 0],
            }
        );

        note("run write to read-only slot".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Mmio {
                addr: 0x4000,
                len: 1,
                write: true,
                data: [0x99, 0, 0, 0, 0, 0, 0, 0],
            }
        );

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
fn vm_set_ram_rejects_unaligned_and_overlapping_ranges() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region0 = host.alloc_backing(2 * PAGE).expect("alloc region0");
        let region1 = host.alloc_backing(PAGE).expect("alloc region1");
        let ram0 = GuestRam::map(&registry, region0.id).expect("map ram0");
        let ram1 = GuestRam::map(&registry, region1.id).expect("map ram1");

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");

        assert_eq!(
            machine.vm.set_ram(0, 1, &ram0, false),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine.vm.set_ram(0, (PAGE as u64) + 0x100, &ram0, false),
            Err(PlatformError::InvalidArgument)
        );

        machine
            .vm
            .set_ram(0, 0, &ram0, false)
            .expect("set_ram slot 0");

        let err = machine
            .vm
            .set_ram(1, PAGE as u64, &ram1, false)
            .expect_err("overlapping memslot must fail");
        assert!(
            matches!(err, PlatformError::Backend(_)),
            "expected KVM backend error for overlapping memslot, got {err:?}"
        );

        let code: &[u8] = &[
            0xb0, 0x77, // mov al, 0x77
            0xe6, 0x80, // out 0x80, al
        ];
        ram0.write(0x1000, code).expect("ram0.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run slot 0 after rejected overlap".into());
        let exit = machine.vcpus[0].run().expect("run");
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x77, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram1);
        drop(ram0);
        host.release_region(region1.id).expect("release region1");
        host.release_region(region0.id).expect("release region0");
    });
}

#[test]
fn guest_ram_map_rejects_unknown_and_private_regions() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));

    assert_eq!(
        GuestRam::map(&registry, RegionId(u64::MAX)).err(),
        Some(PlatformError::InvalidArgument)
    );

    let priv_anon = host.alloc_region(PAGE).expect("alloc_region");
    assert_eq!(
        GuestRam::map(&registry, priv_anon.id).err(),
        Some(PlatformError::InvalidArgument)
    );
    host.release_region(priv_anon.id)
        .expect("release priv_anon");

    let tmp = temp_dir("guest-ram-private-file");
    let path = tmp.path().join("backing.bin");
    fs::write(&path, vec![0x33u8; PAGE]).expect("write temp file");
    let src = host
        .register_readonly_path(&path)
        .expect("register_readonly_path");
    let priv_file = host
        .map_readonly_private(src, 0, PAGE)
        .expect("map_readonly_private");
    assert_eq!(
        GuestRam::map(&registry, priv_file.id).err(),
        Some(PlatformError::InvalidArgument)
    );
    host.release_region(priv_file.id)
        .expect("release priv_file");
    host.unregister_source(src).expect("unregister_source");

    let short = host.alloc_backing(PAGE).expect("alloc_backing");
    let short_entry = registry.get(short.id).expect("short entry");
    let too_long_id = RegionId(BackingRegistry::next_id());
    registry.register(
        too_long_id,
        BackingEntry {
            fd: short_entry.fd,
            fd_offset: 0,
            base: 0,
            len: 2 * PAGE,
            kind: RegionKind::SharedMemfd,
        },
    );
    assert_eq!(
        GuestRam::map(&registry, too_long_id).err(),
        Some(PlatformError::InvalidArgument)
    );
    registry.unregister(too_long_id);

    let past_eof_id = RegionId(BackingRegistry::next_id());
    registry.register(
        past_eof_id,
        BackingEntry {
            fd: short_entry.fd,
            fd_offset: PAGE as u64,
            base: 0,
            len: PAGE,
            kind: RegionKind::SharedMemfd,
        },
    );
    assert_eq!(
        GuestRam::map(&registry, past_eof_id).err(),
        Some(PlatformError::InvalidArgument)
    );
    registry.unregister(past_eof_id);
    host.release_region(short.id).expect("release short");
}

#[test]
fn guest_ram_stays_usable_after_the_host_releases_the_region() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(2 * PAGE).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

    let payload = b"rvisor-guest-ram-survives-release";
    ram.write(0x200, payload).expect("write before release");
    host.release_region(region.id).expect("release_region");
    assert_eq!(
        GuestRam::map(&registry, region.id).err(),
        Some(PlatformError::InvalidArgument)
    );

    let mut readback = vec![0u8; payload.len()];
    ram.read(0x200, &mut readback).expect("read after release");
    assert_eq!(&readback, payload);

    let updated = [0xca, 0xfe, 0xba, 0xbe];
    ram.write(0x400, &updated).expect("write after release");
    let mut updated_read = [0u8; 4];
    ram.read(0x400, &mut updated_read)
        .expect("read updated after release");
    assert_eq!(updated_read, updated);
}

#[test]
fn machine_x86_64_wide_port_and_mmio_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb8, 0x34, 0x12, // mov ax, 0x1234
            0xef, // out dx, ax
            0x66, 0xb8, 0x78, 0x56, 0x34, 0x12, // mov eax, 0x12345678
            0x66, 0xef, // out dx, eax
            0xc7, 0x06, 0x00, 0x80, 0xef, 0xbe, // mov word ptr [0x8000], 0xbeef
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

        note("run pio width 2".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x3f8,
                size: 2,
                write: true,
                data: [0x34, 0x12, 0, 0],
            }
        );

        note("run pio width 4".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x3f8,
                size: 4,
                write: true,
                data: [0x78, 0x56, 0x34, 0x12],
            }
        );

        note("run mmio width 2".into());
        let exit3 = machine.vcpus[0].run().expect("run 3");
        assert_eq!(
            exit3,
            VmExit::Mmio {
                addr: 0x8000,
                len: 2,
                write: true,
                data: [0xef, 0xbe, 0, 0, 0, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

/// A guest finds KVM the way Linux does: the hypervisor bit of CPUID leaf 1, then the signature
/// at leaf 0x4000_0000. The first is the machine's to set; KVM does not report it on every host.
#[test]
fn machine_x86_64_guest_sees_the_hypervisor_bit_and_the_kvm_signature() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xc8, // mov eax, ecx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            0x66, 0xb8, 0x00, 0x00, 0x00, 0x40, // mov eax, 0x4000_0000
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xd8, // mov eax, ebx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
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

        note("run leaf 1".into());
        let VmExit::Pio {
            port: 0x3f8,
            size: 4,
            write: true,
            data,
        } = machine.vcpus[0].run().expect("run 1")
        else {
            panic!("the guest did not report leaf 1");
        };
        let ecx = u32::from_le_bytes(data);
        assert_ne!(
            ecx & (1 << 31),
            0,
            "CPUID.1:ECX {ecx:#010x} lacks the hypervisor bit"
        );

        note("run leaf 0x4000_0000".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x3f8,
                size: 4,
                write: true,
                data: *b"KVMK",
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

/// Hardware PMU CPUID leaves and feature bits are masked out of Vivid x86-64 guests (#2847) so
/// guest kernels do not program unsaved, host-microarchitecture-specific PMU MSRs across snapshots.
#[test]
fn machine_x86_64_guest_does_not_see_pmu_cpuid_leaves() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // Query CPUID leaves 0x1 (ECX), 0xa (EAX|EBX|ECX|EDX), 0x8000_0001 (ECX), and
        // 0x8000_0022 (EAX|EBX|ECX|EDX), emitting each 32-bit result to port 0x3f8.
        let code: &[u8] = &[
            // Leaf 0x0000_0001 -> out ECX
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 0x0000_0001
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xc8, // mov eax, ecx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            // Leaf 0x0000_000a -> out EAX|EBX|ECX|EDX
            0x66, 0xb8, 0x0a, 0x00, 0x00, 0x00, // mov eax, 0x0000_000a
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x09, 0xd8, // or eax, ebx
            0x66, 0x09, 0xc8, // or eax, ecx
            0x66, 0x09, 0xd0, // or eax, edx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            // Leaf 0x8000_0001 -> out ECX
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x80, // mov eax, 0x8000_0001
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xc8, // mov eax, ecx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            // Leaf 0x8000_0022 -> out EAX|EBX|ECX|EDX
            0x66, 0xb8, 0x22, 0x00, 0x00, 0x80, // mov eax, 0x8000_0022
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x09, 0xd8, // or eax, ebx
            0x66, 0x09, 0xc8, // or eax, ecx
            0x66, 0x09, 0xd0, // or eax, edx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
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

        let read_u32 = |label: &str| -> u32 {
            note(label.into());
            let VmExit::Pio {
                port: 0x3f8,
                size: 4,
                write: true,
                data,
            } = machine.vcpus[0].run().expect(label)
            else {
                panic!("guest did not emit {label}");
            };
            u32::from_le_bytes(data)
        };

        let leaf1_ecx = read_u32("leaf 0x1 ECX");
        let leaf0a_any = read_u32("leaf 0xa EAX|EBX|ECX|EDX");
        let ext1_ecx = read_u32("leaf 0x8000_0001 ECX");
        let ext22_any = read_u32("leaf 0x8000_0022 EAX|EBX|ECX|EDX");

        assert_eq!(
            leaf1_ecx & (1 << 15),
            0,
            "CPUID.1:ECX {leaf1_ecx:#010x} must mask PDCM"
        );
        assert_eq!(leaf0a_any, 0, "CPUID.0x0a must be zeroed");
        assert_eq!(
            ext1_ecx & ((1 << 23) | (1 << 24) | (1 << 28)),
            0,
            "CPUID.80000001H:ECX {ext1_ecx:#010x} must mask AMD PerfCtrExt* bits"
        );
        assert_eq!(ext22_any, 0, "CPUID.80000022H must be zeroed");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}
