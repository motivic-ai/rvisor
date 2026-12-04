use crate::harness::*;

#[test]
fn x86_64_ptrace_clean_stub_teardown_and_zero_zombies() {
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_host_bytes(code_reg.base, 0, &[0x0f, 0x05]); // syscall
    let code_addr = 0x0000_0000_0040_0000u64;

    // 1. Destroy vCPU first (keeping space alive for a second vCPU), then destroy space.
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let space1 = plat.new_address_space().expect("space1");
    let pid1 = plat.stub_pid(space1).expect("pid1");
    map_page(
        &plat,
        space1,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map space1");

    let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let mut regs = X86_64::init_user_regs(code_addr, 0x50_0000);
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu1, space1, &mut regs), Ok(Exit::Syscall));

    // Destroying vcpu1 exits only its thread; space1 stays alive and usable by vcpu2.
    let tasks_before = fs::read_dir(format!("/proc/{pid1}/task"))
        .expect("read /proc/<pid1>/task")
        .count();
    assert_eq!(
        tasks_before, 2,
        "expected mm-control thread + 1 vcpu thread before destroy_vcpu"
    );

    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    assert_eq!(
        plat.destroy_vcpu(vcpu1),
        Err(PlatformError::InvalidArgument)
    );

    let tasks_after = fs::read_dir(format!("/proc/{pid1}/task"))
        .expect("read /proc/<pid1>/task after destroy_vcpu")
        .count();
    assert_eq!(
        tasks_after, 1,
        "destroyed vcpu thread must be reaped immediately while mm-control stays alive"
    );

    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");
    regs.rip = code_addr;
    assert_eq!(plat.run(vcpu2, space1, &mut regs), Ok(Exit::Syscall));

    // Switch vcpu2 from space1 to space2 while preserving live FP state across spaces,
    // then destroy space1 BEFORE destroying vcpu2.
    let mut fp_switch = FpState::default_user();
    fp_switch.xmm_space[3] = [0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321];
    plat.set_fp_state(vcpu2, &fx_image(&plat, &fp_switch))
        .expect("set_fp_state before space switch");

    let space2 = plat.new_address_space().expect("space2");
    let pid2 = plat.stub_pid(space2).expect("pid2");
    map_page(
        &plat,
        space2,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map space2");
    regs.rip = code_addr;
    assert_eq!(plat.run(vcpu2, space2, &mut regs), Ok(Exit::Syscall));

    let mut fp_after_switch = vec![0u8; FP_BUF];
    plat.get_fp_state(vcpu2, &mut fp_after_switch)
        .expect("get_fp_state after space switch");
    assert_eq!(
        FpState::from_le_bytes(fp_after_switch[..FpState::FXSAVE_SIZE].try_into().unwrap())
            .xmm_space[3],
        fp_switch.xmm_space[3],
        "FP state must survive vCPU migration across address spaces"
    );

    plat.destroy_address_space(space1).expect("destroy space1");
    assert_eq!(
        plat.destroy_address_space(space1),
        Err(PlatformError::InvalidArgument)
    );
    assert_pid_reaped(pid1);

    // Destroy space2 while vcpu2 is still attached, then destroy vcpu2.
    plat.destroy_address_space(space2).expect("destroy space2");
    assert_pid_reaped(pid2);
    assert_eq!(
        plat.run(vcpu2, space2, &mut regs),
        Err(PlatformError::InvalidArgument)
    );
    plat.destroy_vcpu(vcpu2)
        .expect("destroy vcpu2 after space2");

    // 2. Drop PtracePlatform with active spaces + attached vCPUs -> zero zombies left behind.
    let space3 = plat.new_address_space().expect("space3");
    let space4 = plat.new_address_space().expect("space4");
    let pid3 = plat.stub_pid(space3).expect("pid3");
    let pid4 = plat.stub_pid(space4).expect("pid4");
    assert_eq!(plat.live_stub_count(), 2);

    map_page(
        &plat,
        space3,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map space3");
    let vcpu3 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu3");
    regs.rip = code_addr;
    assert_eq!(plat.run(vcpu3, space3, &mut regs), Ok(Exit::Syscall));

    drop(plat);
    assert_pid_reaped(pid3);
    assert_pid_reaped(pid4);
}

#[test]
fn x86_64_ptrace_concurrent_multi_vcpu_in_shared_space() {
    let host = LinuxHost::new();
    let plat = Arc::new(PtracePlatform::new().expect("PtracePlatform::new"));
    let space = plat.new_address_space().expect("new_address_space");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc data");

    // Each vCPU writes its own 64-bit tag to [rdi] and traps syscall 50 times:
    //   loop:
    //     incq (%rdi)    ; 48 ff 07
    //     movl $39, %eax ; b8 27 00 00 00
    //     syscall        ; 0f 05
    //     decq %rbx      ; 48 ff cb
    //     jnz loop       ; 75 f1 (-15 bytes)
    //     int3           ; cc
    let code: &[u8] = &[
        0x48, 0xff, 0x07, // incq (%rdi)
        0xb8, 0x27, 0x00, 0x00, 0x00, // movl $39, %eax
        0x0f, 0x05, // syscall
        0x48, 0xff, 0xcb, // decq %rbx
        0x75, 0xf1, // jnz loop (-15)
        0xcc, // int3
    ];
    write_host_bytes(code_reg.base, 0, code);

    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;
    map_page(
        plat.as_ref(),
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(
        plat.as_ref(),
        space,
        data_reg.id,
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    const ITERS: u64 = 50;
    let mut handles = Vec::new();
    for worker in 0..4u64 {
        let p = Arc::clone(&plat);
        handles.push(thread::spawn(move || {
            let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
            let mut regs = X86_64::init_user_regs(code_addr, 0x60_0000);
            regs.rdi = data_addr + worker * 64;
            regs.rbx = ITERS;
            for _ in 0..ITERS {
                assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
                regs.rax = worker;
            }
            match p.run(vcpu, space, &mut regs).expect("final trap") {
                Exit::Signal(info) => assert_eq!(info.signo, SIGTRAP),
                other => panic!("worker {worker}: expected SIGTRAP, got {other:?}"),
            }
            p.destroy_vcpu(vcpu).expect("destroy_vcpu");
        }));
    }
    for h in handles {
        h.join().expect("join vcpu worker");
    }

    for worker in 0..4usize {
        let bytes = read_host_bytes(data_reg.base, worker * 64, 8);
        assert_eq!(
            u64::from_le_bytes(bytes.try_into().unwrap()),
            ITERS,
            "worker {worker} counter mismatch"
        );
    }

    let pid = plat.stub_pid(space).expect("stub pid");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    assert_pid_reaped(pid);
}

#[test]
fn x86_64_ptrace_concurrent_destroy_race_zero_deadlock_zero_zombie() {
    // Also exercise isolated `BackingRegistry` + `with_registry` + `registry()`.
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        PtracePlatform::with_registry(Arc::clone(&registry))
            .expect("PtracePlatform::with_registry"),
    );
    assert!(Arc::ptr_eq(&plat.registry(), &registry));

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc shared counter");
    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;

    // +0x00: incq (%rdi); jmp -5 (tight infinite loop updating shared memory)
    // +0x08: syscall
    write_host_bytes(code_reg.base, 0x00, &[0x48, 0xff, 0x07, 0xeb, 0xfb]);
    write_host_bytes(code_reg.base, 0x08, &[0x0f, 0x05]);

    const ROUNDS: usize = 30;

    // Case 1: `destroy_address_space` racing with an actively running guest spin loop.
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_page(
            plat.as_ref(),
            space,
            data_reg.id,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data");

        let counter_addr = data_reg.base;
        // SAFETY: `data_reg.base` is an aligned shared memfd page alive throughout the test.
        unsafe {
            (*(counter_addr as *const AtomicU64)).store(0, Ordering::Release);
        }

        let p_destroy = Arc::clone(&plat);
        let destroyer = thread::spawn(move || {
            // SAFETY: `counter_addr` stays mapped until after `destroyer.join()`.
            let counter = unsafe { &*(counter_addr as *const AtomicU64) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while counter.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                thread::yield_now();
            }
            let guest_ran = counter.load(Ordering::Acquire) != 0;
            p_destroy
                .destroy_address_space(space)
                .expect("destroy space during run");
            assert!(guest_ran, "guest loop never ran before the destroy");
        });

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
        regs.rdi = data_addr;
        let run_res = plat.run(vcpu, space, &mut regs);
        assert!(
            run_res.is_err(),
            "run() on a destroyed space must terminate with an error, got {run_res:?}"
        );
        destroyer.join().expect("join destroyer");
        plat.destroy_vcpu(vcpu).expect("destroy vcpu after race");
        assert_pid_reaped(pid);
    }

    // Case 2: `destroy_address_space` racing simultaneously with `destroy_vcpu`.
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut regs = X86_64::init_user_regs(code_addr + 8, 0x0000_0000_0060_0000);
        regs.rax = syscall::SYS_GETPID;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

        let barrier = Arc::new(Barrier::new(2));
        let b2 = Arc::clone(&barrier);
        let p2 = Arc::clone(&plat);
        let destroyer = thread::spawn(move || {
            b2.wait();
            p2.destroy_address_space(space)
                .expect("destroy space vs destroy_vcpu");
        });

        barrier.wait();
        plat.destroy_vcpu(vcpu)
            .expect("destroy_vcpu vs destroy_address_space");
        destroyer.join().expect("join destroyer");
        assert_pid_reaped(pid);
    }

    // Case 3: `destroy_address_space` racing simultaneously with lazy `spawn_vcpu_thread`
    //         on the first `run()` of a freshly created vCPU.
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let barrier = Arc::new(Barrier::new(2));
        let b2 = Arc::clone(&barrier);
        let p2 = Arc::clone(&plat);
        let destroyer = thread::spawn(move || {
            b2.wait();
            p2.destroy_address_space(space)
                .expect("destroy space vs spawn_vcpu_thread");
        });

        let mut regs = X86_64::init_user_regs(code_addr + 8, 0x0000_0000_0060_0000);
        regs.rax = syscall::SYS_GETPID;
        barrier.wait();
        let _ = plat.run(vcpu, space, &mut regs);
        destroyer.join().expect("join destroyer");
        plat.destroy_vcpu(vcpu)
            .expect("destroy_vcpu after spawn race");
        assert_pid_reaped(pid);
    }
}

/// Regression test for the Linux `exit_ptrace()` missed-wakeup deadlock during
/// multi-threaded `exit_group` teardown:
///
/// 1. Multiple worker OS threads each seize a stub vCPU thread in the same
///    `Space`, then race `destroy_vcpu` + immediate OS-thread exit against a
///    sibling worker thread calling `destroy_address_space` while still owning
///    its own live vCPU in that `Space`.
/// 2. An abandoned tracer OS thread exits without calling `destroy_vcpu` while
///    another thread concurrently calls `destroy_address_space`.
///
/// Both cases must complete promptly with zero deadlocks and zero zombie stubs.
#[test]
fn x86_64_ptrace_destroy_space_vs_exiting_tracer_threads_does_not_deadlock() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        Arc::new(PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry"));

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    // `syscall; jmp $-2`
    write_host_bytes(code_reg.base, 0x00, &[0x0f, 0x05, 0xeb, 0xfc]);
    let code_addr = 0x0000_0000_0040_0000u64;

    // Case 1: 3 worker tracer threads call `destroy_vcpu` and immediately exit
    // their OS threads while a 4th worker thread (which also holds a live vCPU
    // in `space`) concurrently calls `destroy_address_space`.
    const ROUNDS: usize = 32;
    const WORKERS: usize = 4;
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let barrier = Arc::new(Barrier::new(WORKERS));
        let mut handles = Vec::with_capacity(WORKERS);
        for idx in 0..WORKERS {
            let p = Arc::clone(&plat);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
                regs.rax = syscall::SYS_GETPID;
                assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

                b.wait();
                if idx == 0 {
                    p.destroy_address_space(space)
                        .expect("destroy_address_space");
                    p.destroy_vcpu(vcpu).expect("destroy_vcpu on destroyer");
                } else {
                    p.destroy_vcpu(vcpu)
                        .expect("destroy_vcpu on exiting worker");
                }
                // OS thread exits immediately here.
            }));
        }
        for h in handles {
            h.join().expect("worker joined cleanly");
        }
        assert_pid_reaped(pid);
    }

    // Case 2: Tracer thread exits WITHOUT calling `destroy_vcpu` (triggering
    // Linux `exit_ptrace()` unlink/auto-reap) concurrently with another worker
    // calling `destroy_address_space` while holding its own live vCPU.
    for _ in 0..16 {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let barrier = Arc::new(Barrier::new(2));
        let p_abandoned = Arc::clone(&plat);
        let b_abandoned = Arc::clone(&barrier);
        let abandoned = thread::spawn(move || {
            let vcpu = p_abandoned.new_vcpu(&VcpuConfig::default()).expect("vcpu");
            let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
            regs.rax = syscall::SYS_GETPID;
            assert_eq!(p_abandoned.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            b_abandoned.wait();
            // Intentionally exit OS thread without calling `destroy_vcpu`.
        });

        let p_destroyer = Arc::clone(&plat);
        let b_destroyer = Arc::clone(&barrier);
        let destroyer = thread::spawn(move || {
            let vcpu = p_destroyer.new_vcpu(&VcpuConfig::default()).expect("vcpu");
            let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
            regs.rax = syscall::SYS_GETPID;
            assert_eq!(p_destroyer.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            b_destroyer.wait();
            p_destroyer
                .destroy_address_space(space)
                .expect("destroy_address_space vs abandoned tracer");
            p_destroyer
                .destroy_vcpu(vcpu)
                .expect("destroy_vcpu after abandoned tracer");
        });

        abandoned.join().expect("abandoned tracer joined");
        destroyer.join().expect("destroyer joined");
        assert_pid_reaped(pid);
    }

    host.release_region(code_reg.id).expect("release code");
}
