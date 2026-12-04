use crate::harness::*;

#[test]
fn kvm_x86_64_protect_unmap_tlb_invalidation_and_shootdown() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0:
    //   +0x00: mov [rdi], rsi ; syscall  (48 89 37 0f 05)
    //   +0x10: mov rax, [rdi] ; syscall  (48 8b 07 0f 05)
    //   +0x20: inc qword ptr [rdi]; jmp -5 (48 ff 07 eb fb)  (for concurrent shootdown test)
    write_bytes(backing.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    write_bytes(backing.base, 0x10, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    write_bytes(backing.base, 0x20, &[0x48, 0xff, 0x07, 0xeb, 0xfb]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0050_0000u64;
    let data_range = GuestRange::new(data_va, PAGE_SIZE);

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        data_range,
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data RW");

    // 1. Write succeeds on RW mapping (populates guest TLB with RW entry).
    let mut regs = X86_64::init_user_regs(code_va, data_va + PAGE_SIZE - 8);
    regs.rdi = data_va;
    regs.rsi = 0xa5a5_5a5a_dead_beef;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("rw write"),
        Exit::Syscall
    );
    assert_eq!(read_u64(backing.base, PAGE), 0xa5a5_5a5a_dead_beef);

    // 2. `protect` -> READ; immediate re-write on same vCPU/CR3 must fault with WRITE!
    kvm.protect(space, data_range, Prot::READ)
        .expect("protect READ");
    regs.rip = code_va;
    regs.rsi = 0x1111_2222_3333_4444;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write after protect READ"),
        Exit::Fault {
            addr: data_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(read_u64(backing.base, PAGE), 0xa5a5_5a5a_dead_beef);

    // 3. Read still succeeds under Prot::READ.
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read under Prot::READ"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0xa5a5_5a5a_dead_beef);

    // 4. `protect` -> NONE faults on read, then `protect` -> READ restores mapping!
    kvm.protect(space, data_range, Prot::NONE)
        .expect("protect NONE");
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read under Prot::NONE"),
        Exit::Fault {
            addr: data_va,
            access: Access::READ,
        }
    );
    kvm.protect(space, data_range, Prot::READ)
        .expect("restore Prot::READ");
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read after restore"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0xa5a5_5a5a_dead_beef);

    // 5. `unmap` -> read must fault with Access::READ.
    kvm.unmap(space, data_range).expect("unmap data");
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read after unmap"),
        Exit::Fault {
            addr: data_va,
            access: Access::READ,
        }
    );

    // 6. Concurrent cross-thread TLB shootdown: vCPU spins incrementing `[data_va]`
    //    while another thread downgrades `data_va` from RW to READ. Once `protect`
    //    returns, the counter MUST NEVER advance again and vCPU exits with #PF(WRITE).
    kvm.map(
        space,
        data_range,
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("remap data RW for shootdown");
    write_u64(backing.base, 2 * PAGE, 0);

    let kvm_runner = Arc::clone(&kvm);
    let started = Arc::new(AtomicBool::new(false));
    let started_runner = Arc::clone(&started);
    let handle = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va + 0x20, data_va + PAGE_SIZE - 8);
        r.rdi = data_va;
        started_runner.store(true, Ordering::Release);
        kvm_runner.run(vcpu, space, &mut r)
    });

    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    // Wait until guest has executed at least one increment in Ring 3.
    let deadline = Instant::now() + Duration::from_secs(2);
    while read_u64(backing.base, 2 * PAGE) == 0 {
        assert!(
            Instant::now() < deadline,
            "guest failed to start incrementing"
        );
        std::thread::yield_now();
    }

    kvm.protect(space, data_range, Prot::READ)
        .expect("concurrent protect READ");
    let count_after_protect = read_u64(backing.base, 2 * PAGE);
    let exit = handle.join().expect("join runner").expect("runner result");
    assert_eq!(
        exit,
        Exit::Fault {
            addr: data_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(
        read_u64(backing.base, 2 * PAGE),
        count_after_protect,
        "no guest write may occur after protect() returns"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

const WRITER_CODE_VA: u64 = 0x0040_0000;
const WRITER_DATA_VA: u64 = 0x0050_0000;
const WRITER_PROBE_VA: u64 = 0x0060_0000;

/// A fresh VM whose vCPU writes `[WRITER_PROBE_VA]` and then counts at `[WRITER_DATA_VA]`
/// in a loop. Fresh matters: the first exception a VM delivers takes a nested page fault on
/// the IDT/TSS pages, the window in which a kick or shootdown signal interrupts delivery.
struct WriterVm {
    kvm: Arc<KvmPlatform>,
    host: LinuxHost,
    region: RegionId,
    base: usize,
    space: rvisor_kernel_core::SpaceId,
    vcpu: VcpuId,
}

impl WriterVm {
    /// Alternates `KVM_CAP_SYNC_REGS` on and off by `seq`; both share `handle_async_exit`.
    fn new(seq: usize, probe_prot: Prot) -> Self {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let kvm = Arc::new(if seq.is_multiple_of(2) {
            KvmPlatform::with_registry(registry).expect("KvmPlatform")
        } else {
            KvmPlatform::with_registry_without_sync_regs(registry).expect("KvmPlatform")
        });
        let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");
        // `.l: mov [rsi], rax; inc qword [rdi]; jmp .l`
        write_bytes(
            backing.base,
            0,
            &[0x48, 0x89, 0x06, 0x48, 0xff, 0x07, 0xeb, 0xf8],
        );
        let space = kvm.new_address_space().expect("new_address_space");
        for (va, offset, prot) in [
            (WRITER_CODE_VA, 0, Prot::READ.union(Prot::EXEC)),
            (WRITER_DATA_VA, PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
            (WRITER_PROBE_VA, 2 * PAGE_SIZE, probe_prot),
        ] {
            kvm.map(
                space,
                GuestRange::new(va, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: backing.id,
                    offset,
                    len: PAGE_SIZE,
                }),
                prot,
            )
            .expect("map");
        }
        let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        Self {
            kvm,
            host,
            region: backing.id,
            base: backing.base,
            space,
            vcpu,
        }
    }

    fn regs(&self) -> rvisor_kernel_arch::x86_64::Regs {
        let mut r = X86_64::init_user_regs(WRITER_CODE_VA, WRITER_DATA_VA + PAGE_SIZE - 8);
        r.rdi = WRITER_DATA_VA;
        r.rsi = WRITER_PROBE_VA;
        r
    }

    fn counter(&self) -> u64 {
        read_u64(self.base, PAGE)
    }

    fn probe(&self) -> GuestRange {
        GuestRange::new(WRITER_PROBE_VA, PAGE_SIZE)
    }
}

impl Drop for WriterVm {
    fn drop(&mut self) {
        let _ = self.kvm.kick(self.vcpu);
        let _ = self.kvm.destroy_vcpu(self.vcpu);
        let _ = self.kvm.destroy_address_space(self.space);
        let _ = self.host.release_region(self.region);
    }
}

const WRITE_FAULT: Exit = Exit::Fault {
    addr: WRITER_PROBE_VA,
    access: Access::WRITE,
};

/// A guest exception whose delivery a kick or TLB shootdown interrupted is reported as
/// that exception: a write to a revoked page always surfaces as `#PF(WRITE)` at that page
/// (regression: `Fault { addr: 0, access: READ }`, see `docs/roadmap/platform-x86.md` Traps).
#[test]
fn kvm_x86_64_revoke_and_kick_racing_a_faulting_vcpu_report_the_real_fault() {
    if try_kvm().is_none() {
        return;
    }
    run_bounded(Duration::from_secs(90), revoke_and_kick_rounds);
}

fn revoke_and_kick_rounds(step: &dyn Fn(String)) {
    const ROUNDS: usize = 20;
    const KICK_DELAY_STEP: Duration = Duration::from_nanos(250);

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut total_kicks = 0u64;
    for round in 0..ROUNDS {
        // 1. `protect(READ)` revokes a vCPU writing the page in a loop on another thread.
        step(format!("round {round}: revoke, {total_kicks} kicks so far"));
        let vm = WriterVm::new(round, Prot::READ.union(Prot::WRITE));
        let (tx, rx) = mpsc::channel();
        let (kvm, vcpu, space, mut r) = (Arc::clone(&vm.kvm), vm.vcpu, vm.space, vm.regs());
        std::thread::spawn(move || {
            let _ = tx.send(kvm.run(vcpu, space, &mut r));
        });
        let writer_deadline = Instant::now() + Duration::from_secs(5);
        while vm.counter() == 0 {
            assert!(
                Instant::now() < writer_deadline,
                "round {round}: writer never ran"
            );
            std::thread::yield_now();
        }
        vm.kvm
            .protect(vm.space, vm.probe(), Prot::READ)
            .expect("protect READ");
        let after = vm.counter();
        let exit = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer did not return after protect");
        assert_eq!(exit, Ok(WRITE_FAULT), "round {round}: revoke");
        assert!(
            vm.counter() <= after + 1,
            "round {round}: vCPU wrote through the revoked mapping"
        );
        drop(vm);

        // 2. The first fault of a read-only probe races kicks. A kick is sent `delay` after
        //    `run` returned for the one before it, and `delay` grows with every kick: the
        //    kicks sweep the entry and the exception delivery, and the vCPU outruns them
        //    in the end. A kick sent with no pause after the one before lands before the
        //    vCPU has got from entry to its first fault for as long as the kicker is not
        //    preempted, so unpaced kicks can hold `run` off that fault indefinitely.
        let vm = WriterVm::new(round + 1, Prot::READ);
        let started = Instant::now();
        let (tx, rx) = mpsc::channel();
        let (kvm, vcpu, space, regs) = (Arc::clone(&vm.kvm), vm.vcpu, vm.space, vm.regs());
        std::thread::spawn(move || {
            loop {
                let mut r = regs;
                let exit = kvm.run(vcpu, space, &mut r);
                if tx.send(exit).is_err() || exit != Ok(Exit::Kicked) {
                    break;
                }
            }
        });
        let (mut kicks, mut delay) = (0u64, Duration::ZERO);
        let exit = loop {
            assert!(
                Instant::now() < deadline,
                "round {round}: no fault after {kicks} kicked returns in {:?}, last delay \
                 {delay:?} (starved, not stuck)",
                started.elapsed()
            );
            let kick_at = Instant::now() + delay;
            while Instant::now() < kick_at {
                std::hint::spin_loop();
            }
            vm.kvm.kick(vm.vcpu).expect("kick");
            step(format!(
                "round {round}: waiting for `run` to return after kick {kicks}, sent {delay:?} \
                 after the one before; {total_kicks} kicks in earlier rounds"
            ));
            let exit = loop {
                match rx.try_recv() {
                    Ok(exit) => break exit,
                    Err(TryRecvError::Empty) => assert!(
                        Instant::now() < deadline,
                        "round {round}: `run` did not return after kick {kicks}, sent \
                         {delay:?} after the one before (stuck in `run`)"
                    ),
                    Err(TryRecvError::Disconnected) => panic!("round {round}: runner died"),
                }
            };
            if exit != Ok(Exit::Kicked) {
                break exit;
            }
            kicks += 1;
            delay += KICK_DELAY_STEP.max(delay / 32);
        };
        println!(
            "round {round}: fault after {kicks} kicked returns, last delay {delay:?}, {:?}",
            started.elapsed()
        );
        assert_eq!(
            exit,
            Ok(WRITE_FAULT),
            "round {round}: after {kicks} kicks, last delay {delay:?}"
        );
        assert_eq!(vm.counter(), 0, "round {round}: probe stayed read-only");
        total_kicks += kicks;
    }
    assert!(total_kicks > 0, "no kick landed in {ROUNDS} rounds");
}

struct Progress {
    events: u64,
    advanced: u64,
    kicked: u64,
}

const PROGRESS_WINDOWS: u64 = 10;

/// Runs the writer loop for `PROGRESS_WINDOWS` windows of 25 ms while the main thread kicks
/// the vCPU (or, with `shootdown`, re-protects the probe page unchanged, which bumps the TLB
/// generation and waits for the vCPU to leave the guest) `period` after the event before,
/// and counts the windows in which the guest's counter advanced. The runner calls `run`
/// again with the registers it got back after every `Exit::Kicked`, as the kernel does.
fn writer_progress(seq: usize, period: Duration, shootdown: bool) -> Progress {
    let vm = WriterVm::new(seq, Prot::READ.union(Prot::WRITE));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (kvm, vcpu, space, mut r) = (Arc::clone(&vm.kvm), vm.vcpu, vm.space, vm.regs());
    let stop_runner = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut kicked = 0u64;
        let res = loop {
            match kvm.run(vcpu, space, &mut r) {
                Ok(Exit::Kicked) if stop_runner.load(Ordering::SeqCst) => break Ok(kicked),
                Ok(Exit::Kicked) => kicked += 1,
                other => break Err(other),
            }
        };
        let _ = tx.send(res);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while vm.counter() == 0 {
        assert!(Instant::now() < deadline, "writer never ran");
        std::thread::yield_now();
    }
    let (mut events, mut advanced, mut last) = (0u64, 0u64, vm.counter());
    for _ in 0..PROGRESS_WINDOWS {
        let end = Instant::now() + Duration::from_millis(25);
        while Instant::now() < end {
            let at = Instant::now() + period;
            while Instant::now() < at {
                std::hint::spin_loop();
            }
            if shootdown {
                vm.kvm
                    .protect(vm.space, vm.probe(), Prot::READ.union(Prot::WRITE))
                    .expect("protect");
            } else {
                vm.kvm.kick(vm.vcpu).expect("kick");
            }
            events += 1;
        }
        let now = vm.counter();
        advanced += u64::from(now != last);
        last = now;
    }
    stop.store(true, Ordering::SeqCst);
    vm.kvm.kick(vm.vcpu).expect("kick");
    let kicked = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("run did not return after the last kick")
        .expect("writer exit");
    Progress {
        events,
        advanced,
        kicked,
    }
}

/// Kicks, and TLB shootdowns, at least 100 us apart (more often than the kernel kicks today)
/// leave a guest loop advancing when `run` resumes it after each `Exit::Kicked`. Windows
/// without progress come from the host descheduling the vCPU thread; a starved vCPU has none.
#[test]
fn kvm_x86_64_kicks_and_shootdowns_100us_apart_leave_a_guest_loop_advancing() {
    if try_kvm().is_none() {
        return;
    }
    run_bounded(Duration::from_secs(60), |step| {
        for seq in [0, 1] {
            for shootdown in [false, true] {
                let case = format!("sync_regs={} shootdown={shootdown}", seq == 0);
                step(case.clone());
                let p = writer_progress(seq, Duration::from_micros(100), shootdown);
                println!(
                    "{case}: advanced in {} of {PROGRESS_WINDOWS} windows, {} events, {} kicked \
                     returns",
                    p.advanced, p.events, p.kicked
                );
                assert!(
                    p.advanced * 2 >= PROGRESS_WINDOWS,
                    "{case}: guest advanced in only {} of {PROGRESS_WINDOWS} 25 ms windows",
                    p.advanced
                );
                assert!(
                    shootdown || p.kicked > 0,
                    "{case}: no kick made `run` return"
                );
            }
        }
    });
}

#[test]
fn kvm_x86_64_rule_h2_layout_readonly_sources_and_sigreturn_trampoline() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(2 * PAGE).expect("alloc backing");
    let private_anon = host.alloc_region(PAGE).expect("alloc private anon");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let ext1 = MapSource::Extents(ExtentRun {
        region: backing.id,
        offset: 0,
        len: PAGE_SIZE,
    });

    // Reject Rule H2 reserved holes and invalid ranges.
    assert_eq!(
        kvm.map(space, GuestRange::new(0, PAGE_SIZE), ext1, Prot::READ),
        Err(PlatformError::InvalidAddress),
        "must reject low_reserved at 0x0"
    );
    assert_eq!(
        kvm.map(space, GuestRange::new(0x1000, PAGE_SIZE), ext1, Prot::READ),
        Err(PlatformError::InvalidAddress),
        "must reject low_reserved at 0x1000"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(X86_64_LAYOUT.stub_reserved.start, PAGE_SIZE),
            ext1,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress),
        "must reject stub_reserved"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(
                X86_64_LAYOUT.sigreturn_trampoline_page + PAGE_SIZE,
                PAGE_SIZE
            ),
            ext1,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress),
        "must reject non-trampoline vdso_reserved page"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0040_0001, PAGE_SIZE),
            ext1,
            Prot::READ
        ),
        Err(PlatformError::InvalidAddress),
        "must reject unaligned VA"
    );
    assert_eq!(
        kvm.map(space, GuestRange::new(0x0040_0000, 0), ext1, Prot::READ),
        Err(PlatformError::InvalidAddress),
        "must reject zero length"
    );

    // Reject private `Host::alloc_region` and `MapSource::Device`.
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: private_anon.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument),
        "must reject private Host::alloc_region"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: 0,
                offset: 0,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ,
        ),
        Err(PlatformError::Unsupported),
        "must reject MapSource::Device"
    );

    // Verify read-only registered file source (`desc.base == 0`, mmap'd read-only once by KvmPlatform).
    let tmp = temp_dir("rofile");
    let ro_path = tmp.path().join("ro.bin");
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut data = vec![0u8; PAGE];
        data[0..8].copy_from_slice(&0x55aa_ff00_1234_5678u64.to_le_bytes());
        f.write_all(&data).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }
    let ro_src_id = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register_readonly_file");
    let ro_ext = MapSource::Extents(ExtentRun {
        region: RegionId(ro_src_id),
        offset: 0,
        len: PAGE_SIZE,
    });
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0041_0000, PAGE_SIZE),
            ro_ext,
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::InvalidArgument),
        "must reject writable mapping of read-only file source"
    );
    kvm.map(
        space,
        GuestRange::new(0x0041_0000, PAGE_SIZE),
        ro_ext,
        Prot::READ,
    )
    .expect("map read-only file source");

    // Verify guest can read from the read-only file source.
    write_bytes(backing.base, PAGE, &[0x48, 0x8b, 0x07, 0x0f, 0x05]); // mov rax, [rdi]; syscall
    kvm.map(
        space,
        GuestRange::new(0x0042_0000, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map reader code");
    let mut regs = X86_64::init_user_regs(0x0042_0000, 0x0042_0000);
    regs.rdi = 0x0041_0000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read ro file"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0x55aa_ff00_1234_5678);

    // Permit `sigreturn_trampoline_page` RX and execute `SIGRETURN_TRAMPOLINE` bytes.
    write_bytes(backing.base, 0, SIGRETURN_TRAMPOLINE);
    kvm.map(
        space,
        GuestRange::new(X86_64_LAYOUT.sigreturn_trampoline_page, PAGE_SIZE),
        ext1,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map sigreturn trampoline page");

    let mut tramp_regs =
        X86_64::init_user_regs(X86_64_LAYOUT.sigreturn_trampoline_addr, 0x0042_0000);
    let exit = kvm
        .run(vcpu, space, &mut tramp_regs)
        .expect("run sigreturn trampoline");
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(
        X86_64::syscall_nr(&tramp_regs),
        syscall::SYS_RT_SIGRETURN,
        "sigreturn trampoline must trap SYS_RT_SIGRETURN (15)"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.unregister_source(ro_src_id).expect("unregister ro");
    host.release_region(private_anon.id).expect("release anon");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_protect_rejects_write_on_readonly_private_file_after_prot_none() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_backing = host.alloc_backing(PAGE).expect("alloc code backing");

    // +0x00: `mov rax, [rdi]; syscall`
    write_bytes(code_backing.base, 0x00, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    // +0x10: `mov [rdi], rax; syscall`
    write_bytes(code_backing.base, 0x10, &[0x48, 0x89, 0x07, 0x0f, 0x05]);

    let tmp = temp_dir("ro-protect");
    let ro_path = tmp.path().join("ro.bin");
    let expected = 0x1357_9bdf_2468_ace0u64;
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut data = vec![0u8; PAGE];
        data[0..8].copy_from_slice(&expected.to_le_bytes());
        f.write_all(&data).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }

    let ro_src_id = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register_readonly_file");
    let ro_priv_region = host
        .map_readonly_private(ro_src_id, 0, PAGE)
        .expect("map_readonly_private");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let ro_va_a = 0x0050_0000u64;
    let ro_va_b = 0x0051_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    for (va, region) in [(ro_va_a, RegionId(ro_src_id)), (ro_va_b, ro_priv_region.id)] {
        let range = GuestRange::new(va, PAGE_SIZE);
        let src = MapSource::Extents(ExtentRun {
            region,
            offset: 0,
            len: PAGE_SIZE,
        });
        assert_eq!(
            kvm.map(space, range, src, Prot::READ.union(Prot::WRITE)),
            Err(PlatformError::InvalidArgument),
            "map() must reject Prot::WRITE on PrivateFile"
        );
        kvm.map(space, range, src, Prot::READ)
            .expect("map PrivateFile READ");

        // Direct upgrade to WRITE must be rejected.
        assert_eq!(
            kvm.protect(space, range, Prot::READ.union(Prot::WRITE)),
            Err(PlatformError::InvalidArgument),
            "protect(RW) must reject PrivateFile"
        );

        // Transition through Prot::NONE and attempt Prot::WRITE / Prot::RW — must still reject!
        kvm.protect(space, range, Prot::NONE)
            .expect("protect NONE on PrivateFile");
        assert_eq!(
            kvm.protect(space, range, Prot::WRITE),
            Err(PlatformError::InvalidArgument),
            "protect(WRITE) after Prot::NONE must reject PrivateFile"
        );
        assert_eq!(
            kvm.protect(space, range, Prot::READ.union(Prot::WRITE)),
            Err(PlatformError::InvalidArgument),
            "protect(RW) after Prot::NONE must reject PrivateFile"
        );

        // Restoring Prot::READ succeeds and serves exact file bytes, while guest writes fault.
        kvm.protect(space, range, Prot::READ)
            .expect("restore READ on PrivateFile");
        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = va;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("read PrivateFile"),
            Exit::Syscall
        );
        assert_eq!(regs.rax, expected);

        regs.rip = code_va + 0x10;
        regs.rax = 0xdead;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs)
                .expect("write PrivateFile faults"),
            Exit::Fault {
                addr: va,
                access: Access::WRITE,
            }
        );
    }

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_priv_region.id)
        .expect("release ro_priv_region");
    host.unregister_source(ro_src_id)
        .expect("unregister ro_src_id");
    host.release_region(code_backing.id)
        .expect("release code_backing");
}

#[test]
fn kvm_x86_64_protect_and_unmap_skip_unnecessary_tlb_shootdowns() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let page_reg = host.alloc_backing(PAGE).expect("alloc 4k page");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2m page");
    let progress_reg = host.alloc_backing(PAGE).expect("alloc progress");

    // +0x00: touch `[rdi]` (read + write) to set hardware PTE A/D bits, then `syscall`
    //   mov rax, qword ptr [rdi]   ; 48 8b 07
    //   inc rax                    ; 48 ff c0
    //   mov qword ptr [rdi], rax   ; 48 89 07
    //   syscall                    ; 0f 05
    write_bytes(
        code_reg.base,
        0x00,
        &[
            0x48, 0x8b, 0x07, 0x48, 0xff, 0xc0, 0x48, 0x89, 0x07, 0x0f, 0x05,
        ],
    );
    // +0x20: read `[rdi]` into `r12`, then `syscall`
    //   mov r12, qword ptr [rdi]   ; 4c 8b 27
    //   syscall                    ; 0f 05
    write_bytes(code_reg.base, 0x20, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);
    // +0x40: tight write loop on `[rdi]` with host-visible progress at `[rsi]`
    //   inc r12                    ; 49 ff c4
    //   mov qword ptr [rdi], r12   ; 4c 89 27
    //   mov qword ptr [rsi], r12   ; 4c 89 26
    //   jmp -11                    ; eb f5
    write_bytes(
        code_reg.base,
        0x40,
        &[
            0x49, 0xff, 0xc4, 0x4c, 0x89, 0x27, 0x4c, 0x89, 0x26, 0xeb, 0xf5,
        ],
    );
    // +0x60: tight read loop on `[rdi]` with host-visible progress at `[rsi]`
    //   mov rax, qword ptr [rdi]   ; 48 8b 07
    //   inc r12                    ; 49 ff c4
    //   mov qword ptr [rsi], r12   ; 4c 89 26
    //   jmp -11                    ; eb f5
    write_bytes(
        code_reg.base,
        0x60,
        &[
            0x48, 0x8b, 0x07, 0x49, 0xff, 0xc4, 0x4c, 0x89, 0x26, 0xeb, 0xf5,
        ],
    );

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let progress_va = 0x0050_0000u64;
    let page4k_va = 0x0060_0000u64;
    let huge_va = 0x0080_0000u64;
    let hole_va = 0x0100_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(progress_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: progress_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map progress");

    // 1. Unmapped holes: `unmap` and `protect` must NOT bump `tlb_gen`.
    let gen0 = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    kvm.unmap(space, GuestRange::new(hole_va, PAGE_SIZE))
        .expect("unmap 4k hole");
    kvm.unmap(space, GuestRange::new(hole_va, HUGE_2M_U64))
        .expect("unmap 2m hole");
    kvm.protect(space, GuestRange::new(hole_va, PAGE_SIZE), Prot::READ)
        .expect("protect 4k hole");
    kvm.protect(space, GuestRange::new(hole_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect 2m hole");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen0,
        "unmap/protect on unmapped holes must not bump tlb_gen"
    );

    // 2. 4 KiB page: idempotent protect (even after hardware A/D bits are set),
    //    `Prot::NONE -> Prot::READ` upgrade, and `unmap(Prot::NONE)` must NOT bump `tlb_gen`.
    let page4k_src = MapSource::Extents(ExtentRun {
        region: page_reg.id,
        offset: 0,
        len: PAGE_SIZE,
    });
    write_u64(page_reg.base, 0, 0x41);
    kvm.map(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        page4k_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 4k RW");

    let mut regs = X86_64::init_user_regs(code_va, code_va);
    regs.rdi = page4k_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("touch 4k page"),
        Exit::Syscall
    );
    assert_eq!(read_u64(page_reg.base, 0), 0x42);

    let gen_after_touch = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    kvm.protect(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("idempotent 4k RW protect");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_after_touch,
        "idempotent 4 KiB protect must not bump tlb_gen even after A/D bits are set"
    );

    // Restricting RW -> RO MUST bump `tlb_gen`.
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
        .expect("4k RW -> RO");
    let gen_ro = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_ro, gen_after_touch + 1);

    // Idempotent RO -> RO must NOT bump `tlb_gen`.
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
        .expect("idempotent 4k RO");
    assert_eq!(kvm.debug_space_tlb_gen(space).expect("tlb_gen"), gen_ro);

    // Restricting RO -> NONE MUST bump `tlb_gen`.
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::NONE)
        .expect("4k RO -> NONE");
    let gen_none = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_none, gen_ro + 1);

    // Upgrading NONE -> READ must NOT bump `tlb_gen` (no positive TLB entry can exist for P=0).
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
        .expect("4k NONE -> READ");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_none,
        "4 KiB Prot::NONE -> Prot::READ upgrade must not bump tlb_gen"
    );
    regs = X86_64::init_user_regs(code_va + 0x20, code_va);
    regs.rdi = page4k_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read after NONE->READ"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0x42);

    // Transition back to NONE (bumps), then unmap the Prot::NONE 4 KiB PTE (must NOT bump).
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::NONE)
        .expect("4k READ -> NONE");
    let gen_none2 = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_none2, gen_none + 1);

    kvm.unmap(space, GuestRange::new(page4k_va, PAGE_SIZE))
        .expect("unmap 4k NONE");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_none2,
        "unmap of Prot::NONE 4 KiB page must not bump tlb_gen"
    );

    // Full 2 MiB unmap of a 4 KiB PT page retires the PT page -> MUST bump `tlb_gen`
    // (paging-structure-cache safety invariant before freeing retired PT pages).
    kvm.unmap(space, GuestRange::new(page4k_va, HUGE_2M_U64))
        .expect("unmap full 2M retiring empty PT page");
    let gen_retired = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(
        gen_retired,
        gen_none2 + 1,
        "retiring a 4 KiB PT page must bump tlb_gen before freeing it"
    );

    // 3. 2 MiB huge PDE: idempotent full & sub-2 MiB protect (without splitting!),
    //    `Prot::NONE -> Prot::READ`, and `unmap(Prot::NONE)` must NOT bump `tlb_gen`.
    let huge_src = MapSource::Extents(ExtentRun {
        region: huge_reg.id,
        offset: 0,
        len: HUGE_2M_U64,
    });
    write_u64(huge_reg.base, 0, 0x100);
    kvm.map(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 2M huge RW");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    regs = X86_64::init_user_regs(code_va, code_va);
    regs.rdi = huge_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("touch 2M huge page"),
        Exit::Syscall
    );
    assert_eq!(read_u64(huge_reg.base, 0), 0x101);

    let gen_huge = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    kvm.protect(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("idempotent full 2M RW");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge,
        "idempotent full 2 MiB protect must not bump tlb_gen"
    );
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    kvm.protect(
        space,
        GuestRange::new(huge_va + PAGE_SIZE, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("idempotent sub-2M RW");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge,
        "idempotent sub-2 MiB protect must not bump tlb_gen"
    );
    assert_eq!(
        kvm.page_table_stats(space).expect("stats").huge_pdes,
        1,
        "idempotent sub-2 MiB protect must NOT split the 2 MiB huge PDE"
    );

    // Full 2 MiB RW -> NONE (bumps), NONE -> READ (no bump), READ -> NONE (bumps),
    // unmap NONE 2 MiB (no bump).
    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("2M RW -> NONE");
    let gen_huge_none = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_huge_none, gen_huge + 1);

    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::READ)
        .expect("2M NONE -> READ");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge_none,
        "2 MiB Prot::NONE -> Prot::READ upgrade must not bump tlb_gen"
    );
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("2M READ -> NONE");
    let gen_huge_none2 = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_huge_none2, gen_huge_none + 1);

    kvm.unmap(space, GuestRange::new(huge_va, HUGE_2M_U64))
        .expect("unmap 2M NONE");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge_none2,
        "unmap of Prot::NONE 2 MiB huge PDE must not bump tlb_gen"
    );
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 0);

    // 4. Live concurrent vCPU revocation: RW -> RO, RO -> NONE, unmap 4 KiB, unmap 2 MiB
    //    must all bump `tlb_gen` and immediately fault the spinning vCPU.
    let progress_ptr = progress_reg.base as *const AtomicU64;
    let run_until_revoked =
        |rip: u64, target_va: u64, expected_access: Access, revoke: &dyn Fn(&KvmPlatform)| {
            write_u64(progress_reg.base, 0, 0);
            let kvm_t = Arc::clone(&kvm);
            let handle = std::thread::spawn(move || {
                let mut r = X86_64::init_user_regs(rip, code_va);
                r.rdi = target_va;
                r.rsi = progress_va;
                r.r12 = 0;
                kvm_t.run(vcpu, space, &mut r).expect("run spinning vcpu")
            });
            let start = Instant::now();
            loop {
                // SAFETY: `progress_ptr` points to 8-byte aligned host memory in `progress_reg`.
                if unsafe { (*progress_ptr).load(Ordering::Acquire) } > 0 {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "spinning vCPU failed to make progress"
                );
                std::thread::yield_now();
            }
            let gen_before = kvm.debug_space_tlb_gen(space).expect("tlb_gen before");
            revoke(&kvm);
            let gen_after = kvm.debug_space_tlb_gen(space).expect("tlb_gen after");
            assert!(
                gen_after > gen_before,
                "revoking mapped access must bump tlb_gen ({gen_before} -> {gen_after})"
            );
            let exit = handle.join().expect("join spinning vcpu");
            assert_eq!(
                exit,
                Exit::Fault {
                    addr: target_va,
                    access: expected_access,
                }
            );
        };

    // 4a. 4 KiB RW -> RO revokes write.
    kvm.map(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        page4k_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 4k RW for live revoke");
    run_until_revoked(code_va + 0x40, page4k_va, Access::WRITE, &|k| {
        k.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
            .expect("live 4k RW -> RO");
    });

    // 4b. 4 KiB RO -> NONE revokes read.
    run_until_revoked(code_va + 0x60, page4k_va, Access::READ, &|k| {
        k.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::NONE)
            .expect("live 4k RO -> NONE");
    });

    // 4c. 4 KiB unmap revokes write.
    kvm.protect(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("4k NONE -> RW");
    run_until_revoked(code_va + 0x40, page4k_va, Access::WRITE, &|k| {
        k.unmap(space, GuestRange::new(page4k_va, PAGE_SIZE))
            .expect("live 4k unmap");
    });

    // 4d. 2 MiB huge unmap revokes write.
    kvm.map(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 2M RW for live unmap");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);
    run_until_revoked(code_va + 0x40, huge_va, Access::WRITE, &|k| {
        k.unmap(space, GuestRange::new(huge_va, HUGE_2M_U64))
            .expect("live 2M unmap");
    });

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(progress_reg.id)
        .expect("release progress");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(page_reg.id).expect("release page");
    host.release_region(code_reg.id).expect("release code");
}
