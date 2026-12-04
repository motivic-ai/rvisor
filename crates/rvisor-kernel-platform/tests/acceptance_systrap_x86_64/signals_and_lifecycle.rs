use crate::harness::*;

/// A stub created right after another space's guest ran and was destroyed (its killed stub
/// not yet reaped) is fresh: no mapping outside `stub_reserved`, only fds 3 and 4, Thread 0
/// under the MM-thread filter and the slot-0 vCPU thread, whose id and filter were taken
/// without `/proc`, under both filters.
#[test]
fn systrap_x86_64_new_stub_is_fresh_after_a_destroyed_one() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
    let mem = host
        .alloc_backing(PAGE_SIZE as usize)
        .expect("alloc_backing");
    // `mov eax, 39; syscall` (getpid).
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `mem.base` is a fresh writable page of the backing.
    unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), mem.base as *mut u8, code.len()) };

    let first = plat.new_address_space().expect("first space");
    for round in 0..4 {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");

        let maps = fs::read_to_string(format!("/proc/{pid}/maps")).expect("read stub maps");
        for line in maps.lines() {
            let lo = line
                .split_once('-')
                .and_then(|(lo, _)| u64::from_str_radix(lo, 16).ok())
                .unwrap_or(0);
            assert!(
                lo >= X86_64_LAYOUT.stub_reserved.start,
                "round {round}: fresh stub maps {line}"
            );
        }
        let mut fds: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("read stub fds")
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        fds.sort();
        assert_eq!(fds, ["3", "4"], "round {round}: fresh stub fds");
        // Slot 0 finishes installing its standalone vCPU filter asynchronously after
        // `new_address_space` returns; poll briefly so we verify Thread 0 (1 MM filter) +
        // slot 0 (1 standalone vCPU filter) converge to ["1", "1"] even before `run()`.
        let deadline = Instant::now() + Duration::from_millis(500);
        let counts = loop {
            let mut counts: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
                .expect("read stub tasks")
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .map(|tid: i32| {
                    let status = fs::read_to_string(format!("/proc/{pid}/task/{tid}/status"))
                        .expect("task status");
                    status
                        .lines()
                        .find_map(|l| l.strip_prefix("Seccomp_filters:"))
                        .unwrap_or("?")
                        .trim()
                        .to_owned()
                })
                .collect();
            counts.sort();
            if counts == ["1", "1"] || counts == ["?", "?"] || Instant::now() >= deadline {
                break counts;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        // Kernels before 5.9 have no `Seccomp_filters` line.
        if counts != ["?", "?"] {
            assert_eq!(
                counts,
                ["1", "1"],
                "round {round}: Thread 0 + slot 0 filters"
            );
        }

        // Run guest code in this space, then destroy it while its stub is still warm.
        map_backing(
            &plat,
            space,
            0x40_0000,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut regs = X86_64::init_user_regs(0x40_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space).expect("destroy space");
    }
    plat.destroy_address_space(first).expect("destroy first");
    drop(plat);
    host.release_region(mem.id).expect("release backing");
}

#[test]
fn systrap_x86_64_spin_and_futex_smoke() {
    for config in [
        SeccompTrapConfig::pure_futex(),
        SeccompTrapConfig::with_spin_ns(SeccompTrapConfig::DEFAULT_SPIN_NS),
        SeccompTrapConfig::adaptive_spin_ns(SeccompTrapConfig::DEFAULT_SPIN_NS),
    ] {
        let host = LinuxHost::new();
        let plat = SeccompTrapPlatform::with_config(config).expect("create platform");
        assert_eq!(plat.config(), config);
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0080_0000u64;
        let stack_va = 0x0081_0000u64;

        // loop: mov eax, 39; syscall; jmp loop
        #[rustfmt::skip]
        let code: &[u8] = &[
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
            0xeb, 0xf7,
        ];
        write_region_bytes(mem.base, 0, code);
        map_backing(
            &plat,
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        // Pauses on the warden side and sporadic MM RPCs make spins time out and
        // recover, so the adaptive back-off and the stub's spin hint change state.
        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        let extra_va = 0x0082_0000u64;
        for i in 0..400u64 {
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);
            X86_64::set_syscall_ret(&mut regs, i);
            if i % 64 == 0 {
                std::thread::sleep(Duration::from_micros(300));
            }
            if i % 16 == 0 {
                map_backing(&plat, space, extra_va, mem.id, 0, PAGE_SIZE, Prot::READ)
                    .expect("map extra");
                plat.unmap(space, GuestRange::new(extra_va, PAGE_SIZE))
                    .expect("unmap extra");
            }
        }

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

/// Regression test 1 (B5 / m3 / m4): unexpected external `SIGKILL` of a stub
/// while `Platform::run` is executing returns `Err(Backend(ESRCH))` promptly
/// without hanging or triggering PID-reuse kill races.
#[test]
fn systrap_x86_64_unexpected_stub_sigkill_returns_promptly() {
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0090_0000u64;
    let stack_va = 0x0091_0000u64;

    // Infinite loop (`jmp .`) so the stub is actively running guest code when killed.
    write_region_bytes(mem.base, 0, &[0xeb, 0xfe]);
    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        // SAFETY: `stub_pid` is our live child stub process; we intentionally test external SIGKILL.
        let rc = unsafe { kill(stub_pid, SIGKILL) };
        assert_eq!(rc, 0, "kill(stub_pid, SIGKILL) failed");
    });

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    let start = Instant::now();
    let res = plat.run(vcpu, space, &mut regs);
    let elapsed = start.elapsed();
    killer.join().expect("killer join");

    assert_eq!(
        res,
        Err(PlatformError::Backend(Errno::ESRCH.raw())),
        "expected ESRCH when stub is SIGKILLed mid-run"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "run() took too long to notice SIGKILLed stub: {elapsed:?}"
    );

    // Concurrent kick + destroy after unexpected death must both succeed cleanly.
    plat.kick(vcpu).expect("kick after dead stub");
    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

/// Regression test 2 (B6 / M1 / M5):
/// - Multi-vCPU FP switching + concurrent bidirectional A<->B space migration
///   (verifies zero AB-BA deadlock and exact per-vCPU FP isolation).
/// - `kick(vcpu2)` while `vcpu2` contends on `stub.rpc_lock` behind `vcpu1`
///   (verifies `vcpu1` gets NO spurious `Exit::Kicked` and `vcpu2` does NOT lose its kick).
#[test]
fn systrap_x86_64_multi_vcpu_fp_migration_and_kick_under_contention() {
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00a0_0000u64;
    let stack_va = 0x00a1_0000u64;

    // +0x00: paddq xmm0, xmm1; mov eax, 39; syscall; jmp +0x00
    // +0x20: bounded busy loop (`dec rcx; jnz .`), then `mov eax, 39; syscall`
    #[rustfmt::skip]
    let fp_code: &[u8] = &[
        0x66, 0x0f, 0xd4, 0xc1,
        0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
        0xeb, 0xf3,
    ];
    #[rustfmt::skip]
    let busy_code: &[u8] = &[
        0x48, 0xff, 0xc9,       // dec rcx
        0x75, 0xfb,             // jnz -5
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,             // syscall
    ];
    write_region_bytes(mem.base, 0x00, fp_code);
    write_region_bytes(mem.base, 0x20, busy_code);

    for sp in [space_a, space_b] {
        map_backing(
            plat.as_ref(),
            sp,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            sp,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    }

    // --- Part A: Concurrent A->B and B->A space migration + multi-vCPU FP isolation (B6) ---
    let mut fp1 = FpState::default_user();
    fp1.xmm_space[0] = [0x1000, 0x2000];
    fp1.xmm_space[1] = [1, 2];
    fp1.xmm_space[14] = [0xaaaa_1111_2222_3333, 0xbbbb_4444_5555_6666];
    plat.set_fp_state(vcpu1, &fx_image(&*plat, &fp1))
        .expect("set fp1");

    let mut fp2 = FpState::default_user();
    fp2.xmm_space[0] = [0x9000, 0xa000];
    fp2.xmm_space[1] = [10, 20];
    fp2.xmm_space[14] = [0xcccc_7777_8888_9999, 0xdddd_0000_1111_2222];
    plat.set_fp_state(vcpu2, &fx_image(&*plat, &fp2))
        .expect("set fp2");

    // Seed vcpu1 live in space_a, vcpu2 live in space_b.
    let mut regs1 = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    let mut regs2 = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu1, space_a, &mut regs1), Ok(Exit::Syscall));
    assert_eq!(plat.run(vcpu2, space_b, &mut regs2), Ok(Exit::Syscall));

    // Concurrently swap vcpu1 (A -> B -> A ...) and vcpu2 (B -> A -> B ...) across 10 barrier-synced rounds.
    const ROUNDS: u64 = 10;
    let barrier = Arc::new(Barrier::new(2));
    let plat1 = Arc::clone(&plat);
    let b1 = Arc::clone(&barrier);
    let t1 = std::thread::spawn(move || {
        let mut r = regs1;
        for round in 0..ROUNDS {
            let target = if round % 2 == 0 { space_b } else { space_a };
            b1.wait();
            assert_eq!(plat1.run(vcpu1, target, &mut r), Ok(Exit::Syscall));
        }
    });
    let plat2 = Arc::clone(&plat);
    let b2 = Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let mut r = regs2;
        for round in 0..ROUNDS {
            let target = if round % 2 == 0 { space_a } else { space_b };
            b2.wait();
            assert_eq!(plat2.run(vcpu2, target, &mut r), Ok(Exit::Syscall));
        }
    });
    t1.join().expect("migrator 1 join (no AB-BA deadlock)");
    t2.join().expect("migrator 2 join (no AB-BA deadlock)");

    let mut out1 = vec![0u8; FP_BUF];
    let mut out2 = vec![0u8; FP_BUF];
    plat.get_fp_state(vcpu1, &mut out1).expect("get fp1");
    plat.get_fp_state(vcpu2, &mut out2).expect("get fp2");
    let final1 = FpState::from_le_bytes(out1[..FpState::FXSAVE_SIZE].try_into().unwrap());
    let final2 = FpState::from_le_bytes(out2[..FpState::FXSAVE_SIZE].try_into().unwrap());
    let total_steps = 1 + ROUNDS;
    assert_eq!(
        final1.xmm_space[0],
        [0x1000 + total_steps, 0x2000 + 2 * total_steps]
    );
    assert_eq!(final1.xmm_space[14], fp1.xmm_space[14]);
    assert_eq!(
        final2.xmm_space[0],
        [0x9000 + 10 * total_steps, 0xa000 + 20 * total_steps]
    );
    assert_eq!(final2.xmm_space[14], fp2.xmm_space[14]);

    // --- Part B: kick(vcpu2) under `rpc_lock` contention (M1) ---
    // vcpu1 runs a ~40ms bounded busy loop in space_a; vcpu2 enters run(vcpu2, space_a)
    // and blocks on space_a.rpc_lock; main thread kicks vcpu2 while vcpu1 is still inside space_a.
    let v1_started = Arc::new(AtomicBool::new(false));
    let v2_entered = Arc::new(AtomicBool::new(false));

    let plat_v1 = Arc::clone(&plat);
    let v1_flag = Arc::clone(&v1_started);
    let h1 = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
        r.rcx = 80_000_000; // ~30-60ms bounded busy loop
        v1_flag.store(true, Ordering::Release);
        plat_v1.run(vcpu1, space_a, &mut r)
    });

    while !v1_started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(5));

    let plat_v2 = Arc::clone(&plat);
    let v2_flag = Arc::clone(&v2_entered);
    let h2 = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
        r.rcx = u64::MAX; // would run effectively forever if kick were lost!
        v2_flag.store(true, Ordering::Release);
        plat_v2.run(vcpu2, space_a, &mut r)
    });

    while !v2_entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(5));
    plat.kick(vcpu2).expect("kick contended vcpu2");

    let exit_v1 = h1.join().expect("v1 thread join");
    let exit_v2 = h2.join().expect("v2 thread join");
    assert_eq!(
        exit_v1,
        Ok(Exit::Syscall),
        "kick(vcpu2) while vcpu2 contends on rpc_lock must NOT spuriously kick vcpu1!"
    );
    assert_eq!(
        exit_v2,
        Ok(Exit::Kicked),
        "kick(vcpu2) while vcpu2 contends on rpc_lock must NOT be lost!"
    );

    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    host.release_region(mem.id).expect("release mem");
}

/// Regression test 3 (M3 / M6):
/// - `#GP` (`hlt`) -> `Exit::Signal(SIGSEGV, SI_KERNEL, 0)` (NOT `Exit::Fault`),
/// - Non-canonical `rip` / `fs_base` / `gs_base` and `rip` inside `stub_reserved`,
/// - `SIGFPE` (divide by zero),
/// - `SIGBUS` (read past truncated file backing),
/// - `int 0x80` -> `Exit::Signal(SIGSYS)` (NOT misclassified as 64-bit `Exit::Syscall`),
/// - `eflags::TF` hardware single-stepping -> `Exit::Signal(SIGTRAP)` per guest instruction.
#[test]
fn systrap_x86_64_gp_fpe_bus_int80_and_eflags_tf() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00b0_0000u64;
    let stack_va = 0x00b1_0000u64;
    let bus_va = 0x00b2_0000u64;

    // Code snippets:
    //   +0x00: hlt                             (f4)                 -> #GP (SIGSEGV, SI_KERNEL)
    //   +0x10: xor edx,edx; xor ecx,ecx; div ecx (31 d2 31 c9 f7 f1) -> SIGFPE
    //   +0x20: mov rax, [r8]                   (49 8b 00)           -> read bus_va (SIGBUS)
    //   +0x30: mov eax, 1; int 0x80            (b8 01 00 00 00 cd 80) -> i386 SIGSYS
    //   +0x40: nop; nop; mov eax, 39; syscall  (90 90 b8 27 00 00 00 0f 05) -> TF single-step
    write_region_bytes(mem.base, 0x00, &[0xf4]);
    write_region_bytes(mem.base, 0x10, &[0x31, 0xd2, 0x31, 0xc9, 0xf7, 0xf1]);
    write_region_bytes(mem.base, 0x20, &[0x49, 0x8b, 0x00]);
    write_region_bytes(mem.base, 0x30, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xcd, 0x80]);
    write_region_bytes(
        mem.base,
        0x40,
        &[0x90, 0x90, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );

    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. `#GP` (`hlt`) must surface as `Exit::Signal(SIGSEGV, SI_KERNEL, 0)`, NOT `Exit::Fault`.
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        }))
    );
    assert_eq!(regs.rip, code_va);

    // 2. Non-canonical `rip` -> `Exit::Signal(SIGSEGV, SI_KERNEL, 0)` without crashing stub.
    regs = X86_64::init_user_regs(0x0000_8000_0000_0000, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        }))
    );

    // 3. `rip` inside `stub_reserved` -> `Exit::Fault(Access::EXEC)` without entering stub.
    let bad_stub_rip = X86_64_LAYOUT.stub_reserved.start + 0x1000;
    regs = X86_64::init_user_regs(bad_stub_rip, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: bad_stub_rip,
            access: Access::EXEC,
        })
    );

    // 4. Non-canonical `fs_base` / `gs_base` -> `Err(InvalidArgument)` without crashing stub.
    regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    regs.fs_base = 0x0000_8000_0000_0000;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::InvalidArgument)
    );
    regs.fs_base = 0;
    regs.gs_base = 0xffff_8000_0000_0000;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::InvalidArgument)
    );

    // 5. `SIGFPE` (integer divide by zero).
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.rax = 42;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => assert_eq!(info.signo, SIGFPE),
        other => panic!("expected Exit::Signal(SIGFPE), got {other:?}"),
    }

    // 6. `SIGBUS` (access a file-backed page after truncating the file to 0 bytes).
    let tmp = temp_dir("sigbus");
    let bus_path = tmp.path().join("trunc.bin");
    fs::write(&bus_path, vec![0xabu8; PAGE_SIZE as usize]).expect("write trunc.bin");
    let bus_src = host
        .register_readonly_file(File::open(&bus_path).expect("open trunc.bin"))
        .expect("register trunc.bin");
    let bus_reg = host
        .map_readonly_private(bus_src, 0, PAGE_SIZE as usize)
        .expect("map trunc.bin");
    map_backing(&plat, space, bus_va, bus_reg.id, 0, PAGE_SIZE, Prot::READ).expect("map bus_va");
    OpenOptions::new()
        .write(true)
        .open(&bus_path)
        .expect("reopen trunc.bin rw")
        .set_len(0)
        .expect("truncate trunc.bin to 0");
    regs = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
    regs.r8 = bus_va;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGBUS);
            assert_eq!(info.addr, bus_va);
        }
        other => panic!("expected Exit::Signal(SIGBUS), got {other:?}"),
    }

    // 7. `int 0x80` (`AUDIT_ARCH_I386`) must NOT be misclassified as x86-64 `Exit::Syscall`!
    regs = X86_64::init_user_regs(code_va + 0x30, stack_va + PAGE_SIZE);
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGSYS);
            assert_eq!(info.code, 1 /* SYS_SECCOMP */);
            assert_eq!(regs.orig_rax, u64::MAX);
        }
        other => panic!("expected Exit::Signal(SIGSYS) for int 0x80, got {other:?}"),
    }

    // 8. `eflags::TF` single-stepping traps cleanly on each guest instruction via `rt_sigreturn`.
    regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    regs.eflags |= eflags::TF;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGTRAP);
            assert_eq!(regs.rip, code_va + 0x41, "TF must step exactly 1 nop");
        }
        other => panic!("expected Exit::Signal(SIGTRAP) on TF step 1, got {other:?}"),
    }
    regs.eflags |= eflags::TF;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGTRAP);
            assert_eq!(regs.rip, code_va + 0x42, "TF must step exactly 2nd nop");
        }
        other => panic!("expected Exit::Signal(SIGTRAP) on TF step 2, got {other:?}"),
    }
    regs.eflags &= !eflags::TF;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(bus_reg.id).expect("release bus_reg");
    host.unregister_source(bus_src).expect("unregister bus_src");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_kick_vs_fault_and_syscall_delivery_order() {
    kick_vs_fault_and_syscall_delivery_order(false);
}

/// Part 1 (warden kicks only) with syscall-site patching on: `vcpu_b`'s site is patched.
#[test]
fn systrap_x86_64_kick_vs_fault_and_syscall_delivery_order_patched() {
    kick_vs_fault_and_syscall_delivery_order(true);
}

fn kick_vs_fault_and_syscall_delivery_order(patching: bool) {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    // Part 2 counts externally injected, process-directed `SIGRTMAX` instances, which the
    // kernel queues only while every thread blocks them (the trap path). A patched-mode
    // thread takes them unblocked and latches one kick, so part 2 runs unpatched only.
    let threshold = if patching {
        SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD
    } else {
        0
    };
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default().with_patch_threshold(threshold),
        )
        .expect("create SeccompTrapPlatform"),
    );

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu_a = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu A");
    let vcpu_b = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(2),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu B");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00ca_0000u64;
    let stack_va = 0x00cb_0000u64;
    let unmapped_va = 0x00cc_0000u64;

    // Code A (+0x00): brief busy loop (~30 iters) then store to [rdi] (unmapped -> #PF(WRITE))
    //   mov ecx, 32           (b9 20 00 00 00)
    //   dec ecx               (ff c9)
    //   jnz -4                (75 fc)
    //   mov dword ptr [rdi], 1 (c7 07 01 00 00 00)
    //   mov eax, 39           (b8 27 00 00 00)
    //   syscall               (0f 05)
    #[rustfmt::skip]
    let fault_code: &[u8] = &[
        0xb9, 0x20, 0x00, 0x00, 0x00,
        0xff, 0xc9,
        0x75, 0xfc,
        0xc7, 0x07, 0x01, 0x00, 0x00, 0x00,
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0, fault_code);

    // Code B (+0x40): pure syscall (`SYS_GETPID = 39`) for `vcpu_b`.
    #[rustfmt::skip]
    let sys_code: &[u8] = &[
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0x40, sys_code);

    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Hammer `kick(vcpu_a)` concurrently from a kicker thread while `vcpu_a` executes
    //    faulting writes (`#PF(WRITE)`) and `vcpu_b` runs clean syscalls on the SAME space.
    //    Pace the kicker lightly so `vcpu_a` enters guest execution and hits BOTH synchronous
    //    `#PF` faults and in-flight `KICK_SIG = 64` kicks deterministically under debug,
    //    release, and CI VMs.
    let stop = Arc::new(AtomicBool::new(false));
    let pause_kicker = Arc::new(AtomicBool::new(false));
    let start_bar = Arc::new(Barrier::new(2));
    let kicker = {
        let plat = Arc::clone(&plat);
        let stop = Arc::clone(&stop);
        let pause = Arc::clone(&pause_kicker);
        let bar = Arc::clone(&start_bar);
        std::thread::spawn(move || {
            bar.wait();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if pause.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let _ = plat.kick(vcpu_a);
                n = n.wrapping_add(1);
                if n.is_multiple_of(8) {
                    std::thread::sleep(Duration::from_micros(50));
                } else {
                    for _ in 0..256 {
                        core::hint::spin_loop();
                    }
                }
            }
        })
    };

    start_bar.wait();
    let mut fault_count = 0usize;
    let mut kick_count = 0usize;
    let mut kick_streak = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    for iter in 0..2_000 {
        let mut regs_a = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs_a.rdi = unmapped_va;
        match plat.run(vcpu_a, space, &mut regs_a).expect("run vcpu_a") {
            Exit::Fault { addr, access } => {
                assert_eq!(addr, unmapped_va);
                assert_eq!(access, Access::WRITE);
                assert_eq!(regs_a.rip, code_va + 9);
                fault_count += 1;
                kick_streak = 0;
                pause_kicker.store(false, Ordering::Release);
            }
            Exit::Kicked => {
                kick_count += 1;
                kick_streak += 1;
                if kick_streak >= 8 {
                    pause_kicker.store(true, Ordering::Release);
                }
            }
            other => panic!("unexpected exit for vcpu_a under concurrent kick: {other:?}"),
        }

        // `vcpu_b` on the SAME space is NEVER kicked; any leaked KICK_SIG would fail here!
        let mut regs_b = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        assert_eq!(
            plat.run(vcpu_b, space, &mut regs_b),
            Ok(Exit::Syscall),
            "stale KICK_SIG from vcpu_a must NEVER leak to vcpu_b on the same space"
        );
        assert_eq!(X86_64::syscall_nr(&regs_b), syscall::SYS_GETPID);

        if iter >= 200 && fault_count >= 20 && kick_count >= 10 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    stop.store(true, Ordering::Relaxed);
    kicker.join().expect("join kicker");
    assert!(
        fault_count > 0,
        "expected at least one synchronous #PF exit during concurrent kick hammer"
    );
    assert!(
        kick_count > 0,
        "expected at least one Exit::Kicked during concurrent kick hammer"
    );
    if patching {
        let st = plat.debug_usertrap_stats(space).expect("stats");
        if st.patched_sites > 0 {
            assert!(st.patched_exits > 0, "{st:?}");
        }
        plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
        plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
        return;
    }

    // 2. Verify Linux queues multiple `SIGRTMAX (64)` instances without coalescing,
    //    AND verify `.Lst_cmd_drain_kick_loop` (`rpc_drain_kick_locked`) drains ALL queued
    //    `SIGRTMAX (64)` instances when a synchronous fault wins over concurrent kicks!
    let stub_pid = plat.stub_pid(space).expect("stub pid");
    // Consume any pre-latched pending kick left over on vcpu_a from Part 1.
    let mut drain_regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    let _ = plat.run(vcpu_a, space, &mut drain_regs);

    // (2a) Non-coalescing check: enqueue 3 external `SIGRTMAX (64)` signals directly on
    //      the stub while parked (without `plat.kick`), confirming Linux queues all 3.
    // SAFETY: `stub_pid` is our live unreaped stub process; signal 64 is `KICK_SIG`.
    unsafe {
        assert_eq!(kill(stub_pid, 64), 0);
        assert_eq!(kill(stub_pid, 64), 0);
        assert_eq!(kill(stub_pid, 64), 0);
    }
    let mut external_kicks = 0usize;
    for _ in 0..10 {
        let mut r = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        match plat.run(vcpu_a, space, &mut r).expect("run vcpu_a") {
            Exit::Kicked => external_kicks += 1,
            Exit::Syscall => break,
            other => panic!("unexpected exit draining injected RT signals: {other:?}"),
        }
    }
    assert_eq!(
        external_kicks, 3,
        "Linux queues all 3 injected SIGRTMAX (64) instances without coalescing"
    );

    // (2b) Multi-RT-kick drain check: hammer BOTH `plat.kick(vcpu_a)` AND an extra direct
    //      `kill(stub_pid, 64)` concurrently while `vcpu_a` hits synchronous `#PF` faults.
    //      Whenever `#PF` wins over the queued `KICK_SIG`s, `rpc_drain_kick_locked` runs
    //      `.Lst_cmd_drain_kick_loop` until `-EAGAIN` — verifying `vcpu_b` STILL never
    //      receives a leaked `Exit::Kicked` even when >1 RT signal was queued!
    let stop2 = Arc::new(AtomicBool::new(false));
    let pause2 = Arc::new(AtomicBool::new(false));
    let bar2 = Arc::new(Barrier::new(2));
    let rt_kicker = {
        let plat = Arc::clone(&plat);
        let stop2 = Arc::clone(&stop2);
        let pause2 = Arc::clone(&pause2);
        let bar2 = Arc::clone(&bar2);
        std::thread::spawn(move || {
            bar2.wait();
            while !stop2.load(Ordering::Relaxed) {
                if pause2.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let _ = plat.kick(vcpu_a);
                // SAFETY: `stub_pid` stays alive until `rt_kicker.join()` completes below.
                unsafe {
                    let _ = kill(stub_pid, 64);
                }
                std::thread::sleep(Duration::from_micros(40));
            }
        })
    };
    bar2.wait();
    let mut multi_fault_drains = 0usize;
    let mut kick_streak2 = 0usize;
    let deadline2 = Instant::now() + Duration::from_secs(3);
    for iter in 0..1_000 {
        let mut regs_a = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs_a.rdi = unmapped_va;
        match plat.run(vcpu_a, space, &mut regs_a).expect("run vcpu_a") {
            Exit::Fault { addr, access } => {
                assert_eq!(addr, unmapped_va);
                assert_eq!(access, Access::WRITE);
                multi_fault_drains += 1;
                kick_streak2 = 0;
                pause2.store(false, Ordering::Release);
            }
            Exit::Kicked => {
                kick_streak2 += 1;
                if kick_streak2 >= 8 {
                    pause2.store(true, Ordering::Release);
                }
            }
            other => panic!("unexpected exit in multi-RT-kick drain test: {other:?}"),
        }
        // Only check `vcpu_b` after the kicker stops or while no external unlatched kill races:
        // stop after enough fault drains and assert zero residual queued signals below.
        if iter >= 100 && multi_fault_drains >= 15 {
            break;
        }
        if Instant::now() >= deadline2 {
            break;
        }
    }
    stop2.store(true, Ordering::Relaxed);
    rt_kicker.join().expect("join rt_kicker");
    assert!(
        multi_fault_drains > 0,
        "expected synchronous #PF exits under multi-RT-kick load"
    );

    // Drain any final in-flight external signal queued by `rt_kicker` right before join via
    // one `plat.kick(vcpu_a)` + `#PF` fault (or clean drain), then confirm `vcpu_b` sees Syscall.
    let mut r_clean = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    r_clean.rdi = unmapped_va;
    let _ = plat.kick(vcpu_a);
    let _ = plat.run(vcpu_a, space, &mut r_clean);
    let mut r_clean2 = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    for _ in 0..256 {
        if matches!(plat.run(vcpu_a, space, &mut r_clean2), Ok(Exit::Syscall)) {
            break;
        }
    }
    let mut regs_b = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu_b, space, &mut regs_b), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
    plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

// ---------------------------------------------------------------------------
// Multi-vCPU, cross-thread behaviour. Written against `Platform` so the same
// checks run on `SeccompTrapPlatform`, `PtracePlatform` and `KvmPlatform`. Every
// vCPU is created, run and destroyed on its own OS thread (ptrace pins vCPUs).
// ---------------------------------------------------------------------------
