use crate::harness::*;

fn try_watch_missing<F>(
    ram: &GuestRam,
    ranges: &[(u64, u64)],
    on_fault: F,
) -> Option<rvisor_kernel_platform::MissingWatch>
where
    F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
{
    match ram.watch_missing(ranges, on_fault) {
        Ok(w) => Some(w),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping userfaultfd test: kernel-mode userfaultfd unavailable");
            None
        }
        Err(e) => panic!("unexpected watch_missing error: {e:?}"),
    }
}

#[test]
fn machine_x86_64_missing_guest_read_and_write_fill_and_map_piece_dirty_tracking() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("setup backing file and reserved GuestRam".into());
        let tmp = temp_dir("kvm-missing-rw-dirty");
        let img_path = tmp.path().join("missing.img");
        let mut original = vec![0u8; 2 * PAGE];
        original[0..PAGE].fill(0x61);
        original[PAGE..2 * PAGE].fill(0x62);
        fs::write(&img_path, &original).expect("write image");
        let file = Arc::new(File::open(&img_path).expect("open image"));

        let ram = Arc::new(GuestRam::reserve((16 * PAGE) as u64).expect("reserve"));
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]  (missing read -> fill)
            0xe6, 0x81, // out 0x81, al
            0xc6, 0x06, 0x00, 0x50,
            0xaa, // mov byte ptr [0x5000], 0xaa (missing write -> fill)
            0xa0, 0x00, 0x60, // mov al, [0x6000]  (missing read -> map_piece)
            0xe6, 0x82, // out 0x82, al
            0xc6, 0x06, 0x00, 0x70,
            0xbb, // mov byte ptr [0x7000], 0xbb (missing write -> map_piece)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("write code");

        let fault_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let fault_offsets_cb = Arc::clone(&fault_offsets);
        let ram_cb = Arc::clone(&ram);
        let file_cb = Arc::clone(&file);
        let Some(watch) = try_watch_missing(
            &ram,
            &[((4 * PAGE) as u64, (4 * PAGE) as u64)],
            move |off, len| {
                assert_eq!(len, PAGE as u64);
                fault_offsets_cb.lock().unwrap().push(off);
                match off {
                    0x4000 => ram_cb.fill(0x4000, &vec![0x41u8; PAGE]),
                    0x5000 => ram_cb.fill(0x5000, &vec![0x42u8; PAGE]),
                    0x6000 => ram_cb.map_piece(0x6000, file_cb.as_fd(), 0, PAGE as u64),
                    0x7000 => ram_cb.map_piece(0x7000, file_cb.as_fd(), PAGE as u64, PAGE as u64),
                    other => panic!("unexpected fault offset outside declared range: 0x{other:x}"),
                }
            },
        ) else {
            return;
        };

        let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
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
            machine.vcpus[0].run().expect("run read fill"),
            VmExit::Pio {
                port: 0x81,
                size: 1,
                write: true,
                data: [0x41, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run read map_piece"),
            VmExit::Pio {
                port: 0x82,
                size: 1,
                write: true,
                data: [0x61, 0, 0, 0],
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
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = [5u64, 7]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        // Page 1 (code) and page 4 (`UFFDIO_COPY` installs a writable anon PTE)
        // may be logged by KVM's dirty ring on first SPTE creation.
        let allowed_extra: BTreeSet<DirtyPage> = [1u64, 4]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        assert_dirty_set(&dirty, &required, &allowed_extra);
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 6 }));

        let mut check = [0u8; 2];
        ram.read(0x4000, &mut check).expect("read 0x4000");
        assert_eq!(check, [0x41, 0x41]);
        ram.read(0x5000, &mut check).expect("read 0x5000");
        assert_eq!(check, [0xaa, 0x42]);
        ram.read(0x6000, &mut check).expect("read 0x6000");
        assert_eq!(check, [0x61, 0x61]);
        ram.read(0x7000, &mut check).expect("read 0x7000");
        assert_eq!(check, [0xbb, 0x62]);

        let seen: BTreeSet<u64> = fault_offsets.lock().unwrap().iter().copied().collect();
        assert_eq!(seen, [0x4000, 0x5000, 0x6000, 0x7000].into_iter().collect());

        watch.stop().expect("watch stop");
        drop(machine);
        drop(ram);
        drop(file);
        assert_eq!(
            fs::read(&img_path).expect("read backing file"),
            original,
            "backing file must remain unmodified"
        );
    });
}

#[test]
fn machine_x86_64_missing_two_vcpus_fault_one_range_single_supply() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(15), move |note| {
        for use_map_piece in [false, true] {
            note(format!(
                "start 2-vcpu missing test map_piece={use_map_piece}"
            ));
            let tmp = temp_dir("kvm-missing-2vcpu");
            let img_path = tmp.path().join("unit.img");
            let mut unit = vec![0u8; 2 * PAGE];
            unit[0..PAGE].fill(0x73);
            unit[PAGE..2 * PAGE].fill(0x74);
            fs::write(&img_path, &unit).expect("write unit");
            let file = Arc::new(File::open(&img_path).expect("open unit"));

            let ram = Arc::new(GuestRam::reserve((8 * PAGE) as u64).expect("reserve"));
            ram.write(0x0500, &[0u8; 16]).expect("zero sync area");

            // BSP at 0x1000: wake AP at 0x2000, wait for [0x0508]==1, set [0x0509]=1,
            // read missing [0x4000] and out 0x81, then hlt.
            let bsp_code: &[u8] = &[
                0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b
                0x0f, 0x32, // rdmsr
                0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, // or eax, 0x0c00
                0x0f, 0x30, // wrmsr
                0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f
                0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
                0x66, 0x31, 0xd2, // xor edx, edx
                0x0f, 0x30, // wrmsr
                0x66, 0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830
                0x66, 0xb8, 0x00, 0x45, 0x00, 0x00, // mov eax, 0x4500 (INIT)
                0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
                0x0f, 0x30, // wrmsr
                // send_sipi:
                0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI -> 0x2000)
                0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
                0x0f, 0x30, // wrmsr
                0xbb, 0x00, 0x04, // mov bx, 0x0400
                0x4b, // dec bx
                0x75, 0xfd, // jnz $-1
                0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
                0x74, 0xe5, // jz send_sipi
                0xc6, 0x06, 0x09, 0x05, 0x01, // mov byte ptr [0x0509], 1
                0xa0, 0x00, 0x40, // mov al, [0x4000]
                0xe6, 0x81, // out 0x81, al
                0xf4, // hlt
            ];
            // AP at 0x2000: zero ds, set [0x0508]=1, wait for [0x0509]==1,
            // read missing [0x5000] and out 0x82, then hlt.
            let ap_code: &[u8] = &[
                0x31, 0xc0, // xor ax, ax
                0x8e, 0xd8, // mov ds, ax
                0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
                // wait_go:
                0x80, 0x3e, 0x09, 0x05, 0x00, // cmp byte ptr [0x0509], 0
                0x74, 0xf9, // jz wait_go
                0xa0, 0x00, 0x50, // mov al, [0x5000]
                0xe6, 0x82, // out 0x82, al
                0xf4, // hlt
            ];
            ram.write(0x1000, bsp_code).expect("write bsp");
            ram.write(0x2000, ap_code).expect("write ap");

            let supply_calls = Arc::new(AtomicU32::new(0));
            let supply_calls_cb = Arc::clone(&supply_calls);
            let ram_cb = Arc::clone(&ram);
            let file_cb = Arc::clone(&file);
            let unit_cb = unit.clone();
            let Some(watch) =
                try_watch_missing(&ram, &[(0x4000, (2 * PAGE) as u64)], move |_off, _len| {
                    std::thread::sleep(Duration::from_millis(10));
                    supply_calls_cb.fetch_add(1, Ordering::SeqCst);
                    if use_map_piece {
                        ram_cb.map_piece(0x4000, file_cb.as_fd(), 0, (2 * PAGE) as u64)
                    } else {
                        ram_cb.fill(0x4000, &unit_cb)
                    }
                })
            else {
                return;
            };

            let machine = X86_64::build(
                &kvm,
                &X86_64VmConfig::default(),
                &[X86_64VcpuConfig, X86_64VcpuConfig],
            )
            .expect("X86_64::build");
            machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("set_boot_state");

            let k0 = machine.vcpus[0].kicker();
            let k1 = machine.vcpus[1].kicker();
            let (out0, out1) = std::thread::scope(|s| {
                let _g0 = KickOnDrop(k0);
                let _g1 = KickOnDrop(k1);
                let t0 = s.spawn(|| {
                    loop {
                        match machine.vcpus[0].run().expect("run vcpu 0") {
                            VmExit::Pio {
                                port: 0x81,
                                size: 1,
                                write: true,
                                data,
                            } => return data[0],
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 0 exit: {other:?}"),
                        }
                    }
                });
                let t1 = s.spawn(|| {
                    loop {
                        match machine.vcpus[1].run().expect("run vcpu 1") {
                            VmExit::Pio {
                                port: 0x82,
                                size: 1,
                                write: true,
                                data,
                            } => return data[0],
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 1 exit: {other:?}"),
                        }
                    }
                });
                (t0.join().expect("join 0"), t1.join().expect("join 1"))
            });

            assert_eq!(out0, 0x73);
            assert_eq!(out1, 0x74);
            assert_eq!(supply_calls.load(Ordering::SeqCst), 1);
            watch.stop().expect("watch stop");
        }
    });
}

#[test]
fn machine_x86_64_missing_failing_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        for (label, cb_err, expected_err) in [
            (
                "explicit error",
                Err(PlatformError::Backend(5)),
                PlatformError::Backend(5),
            ),
            ("ok without supply", Ok(()), PlatformError::InvalidArgument),
        ] {
            note(format!("failing resolver case: {label}"));
            let ram = GuestRam::reserve((8 * PAGE) as u64).expect("reserve");
            let code: &[u8] = &[
                0xa0, 0x00, 0x40, // mov al, [0x4000]
                0xe6, 0x80, // out 0x80, al (must never be reached!)
                0xf4, // hlt
            ];
            ram.write(0x1000, code).expect("write code");

            let Some(watch) = try_watch_missing(&ram, &[(0x4000, PAGE as u64)], move |_, _| cb_err)
            else {
                return;
            };

            let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
                .expect("build");
            machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("set_boot_state");

            // KVM_RUN must unblock with EFAULT (14) without reaching `out 0x80`.
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
            assert_eq!(watch.error(), Some(expected_err));
            assert_eq!(watch.stop(), Err(expected_err));
            // Even after watch drop, the failed page stays PROT_NONE (never zero bytes).
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        }
    });
}

#[test]
fn machine_x86_64_missing_panicking_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let ram = GuestRam::reserve((8 * PAGE) as u64).expect("reserve");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]
            0xe6, 0x80, // out 0x80, al (must never be reached!)
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("write code");

        let Some(watch) = try_watch_missing(&ram, &[(0x4000, (2 * PAGE) as u64)], move |_, _| {
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).expect("build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page".into());
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        assert_eq!(watch.error(), Some(PlatformError::Backend(5)));
        // The watch ended with its thread: the page nobody touched cannot be supplied any more.
        assert_eq!(
            ram.fill(0x5000, &vec![0u8; PAGE]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
    });
}

#[test]
fn machine_x86_64_missing_resolver_panicking_during_stop_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let ram = GuestRam::reserve((8 * PAGE) as u64).expect("reserve");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]
            0xe6, 0x80, // out 0x80, al (must never be reached!)
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("write code");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (stopping_tx, stopping_rx) = std::sync::mpsc::channel::<()>();
        let Some(watch) = try_watch_missing(&ram, &[(0x4000, (2 * PAGE) as u64)], move |_, _| {
            let _ = entered_tx.send(());
            let _ = stopping_rx.recv_timeout(Duration::from_secs(5));
            // `stop` sets its flag before it joins this thread; give it time to get there.
            std::thread::sleep(Duration::from_millis(300));
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).expect("build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page, then stop while the resolver is running".into());
        std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the resolver was called");
            stopping_tx.send(()).expect("the resolver is waiting");
            assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Err(PlatformError::Backend(14))
            );
        });
    });
}
