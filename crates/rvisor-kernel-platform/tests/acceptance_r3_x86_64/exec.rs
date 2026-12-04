use crate::harness::*;

#[test]
fn x86_64_ptrace_syscall_trap_args_fs_base_tls_and_resume() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
    let tls_reg = host.alloc_backing(PAGE).expect("alloc tls backing");
    let stack_reg = host.alloc_backing(PAGE).expect("alloc stack backing");

    // Guest code:
    //   movq %fs:0, %r12     ; 64 4c 8b 24 25 00 00 00 00 (9 bytes)
    //   syscall              ; 0f 05                      (2 bytes, rip after = +11)
    //   addq $1, %rax        ; 48 83 c0 01                (4 bytes)
    //   syscall              ; 0f 05                      (2 bytes, rip after = +17)
    let code: &[u8] = &[
        0x64, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // movq %fs:0, %r12
        0x0f, 0x05, // syscall #1
        0x48, 0x83, 0xc0, 0x01, // addq $1, %rax
        0x0f, 0x05, // syscall #2
    ];
    write_host_bytes(code_reg.base, 0, code);

    let tls_canary: u64 = 0xDEAD_BEEF_CAFE_BABE;
    write_host_bytes(tls_reg.base, 0, &tls_canary.to_le_bytes());

    let code_addr = 0x0000_0000_0040_0000u64;
    let tls_addr = 0x0000_0000_0050_0000u64;
    let stack_addr = 0x0000_0000_0060_0000u64;

    map_page(
        dyn_plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(dyn_plat, space, tls_reg.id, tls_addr, Prot::READ).expect("map tls");
    map_page(
        dyn_plat,
        space,
        stack_reg.id,
        stack_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_addr, stack_addr + PAGE_SIZE);
    regs.rax = syscall::SYS_WRITE;
    regs.rdi = 0x1111_2222_3333_4444;
    regs.rsi = 0x5555_6666_7777_8888;
    regs.rdx = 0x9999_aaaa_bbbb_cccc;
    regs.r10 = 0xdddd_eeee_ffff_0001;
    regs.r8 = 0x0123_4567_89ab_cdef;
    regs.r9 = 0xfedc_ba98_7654_3210;
    X86_64::set_tls(&mut regs, tls_addr);
    regs.gs_base = tls_addr + 0x100;

    let exit1 = dyn_plat
        .run(vcpu, space, &mut regs)
        .expect("run syscall #1");
    assert_eq!(exit1, Exit::Syscall);
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_WRITE);
    assert_eq!(regs.rax, syscall::SYS_WRITE);
    assert_eq!(regs.orig_rax, syscall::SYS_WRITE);
    assert_eq!(
        X86_64::syscall_args(&regs),
        [
            0x1111_2222_3333_4444,
            0x5555_6666_7777_8888,
            0x9999_aaaa_bbbb_cccc,
            0xdddd_eeee_ffff_0001,
            0x0123_4567_89ab_cdef,
            0xfedc_ba98_7654_3210,
        ]
    );
    assert_eq!(
        regs.r12, tls_canary,
        "guest %fs:0 read must observe fs_base"
    );
    assert_eq!(X86_64::tls(&regs), tls_addr, "fs_base must be preserved");
    assert_eq!(regs.gs_base, tls_addr + 0x100, "gs_base must be preserved");
    assert_eq!(regs.rip, code_addr + 11);

    // Return -512 (-ERESTARTSYS) from syscall #1 to ensure Linux host restart logic
    // does NOT rewind rip or alter rax on resume.
    let synthetic_ret = (-512i64) as u64;
    X86_64::set_syscall_ret(&mut regs, synthetic_ret);

    let exit2 = dyn_plat
        .run(vcpu, space, &mut regs)
        .expect("run syscall #2");
    assert_eq!(exit2, Exit::Syscall);
    assert_eq!(regs.rip, code_addr + 17);
    assert_eq!(regs.orig_rax, synthetic_ret.wrapping_add(1));
    assert_eq!(regs.rax, synthetic_ret.wrapping_add(1));
    assert_eq!(regs.fs_base, tls_addr);

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_fp_state_round_trip_and_sse_execution() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    // Buffer-size validation (< 512 must return InvalidArgument).
    let mut small = [0u8; 511];
    assert_eq!(
        dyn_plat.get_fp_state(vcpu, &mut small),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.set_fp_state(vcpu, &small),
        Err(PlatformError::InvalidArgument)
    );

    let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
    let data_reg = host.alloc_backing(PAGE).expect("alloc data backing");

    // Guest SSE code:
    //   paddq  %xmm1, %xmm0     ; 66 0f d4 c1  (xmm0 += xmm1 as two u64 lanes)
    //   movdqu %xmm0, (%rdi)    ; f3 0f 7f 07  (store updated xmm0 to [rdi])
    //   syscall                 ; 0f 05
    //   paddq  %xmm1, %xmm0     ; 66 0f d4 c1  (second run without set_fp_state!)
    //   syscall                 ; 0f 05
    let code: &[u8] = &[
        0x66, 0x0f, 0xd4, 0xc1, // paddq %xmm1, %xmm0
        0xf3, 0x0f, 0x7f, 0x07, // movdqu %xmm0, (%rdi)
        0x0f, 0x05, // syscall #1
        0x66, 0x0f, 0xd4, 0xc1, // paddq %xmm1, %xmm0
        0x0f, 0x05, // syscall #2
    ];
    write_host_bytes(code_reg.base, 0, code);

    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;
    map_page(
        dyn_plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(
        dyn_plat,
        space,
        data_reg.id,
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    // Populate distinct values across XMM registers BEFORE first run().
    let mut fp_in = FpState::default_user();
    fp_in.xmm_space[0] = [0x0000_0000_0000_1000, 0x0000_0000_0000_2000];
    fp_in.xmm_space[1] = [0x0000_0000_0000_002a, 0x0000_0000_0000_0099];
    fp_in.xmm_space[7] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    fp_in.xmm_space[15] = [0xcafe_babe_dead_beef, 0x0102_0304_0506_0708];

    let fp_in_bytes = fx_image(dyn_plat, &fp_in);
    dyn_plat
        .set_fp_state(vcpu, &fp_in_bytes)
        .expect("set_fp_state before run");

    let mut regs = X86_64::init_user_regs(code_addr, data_addr + PAGE_SIZE);
    regs.rdi = data_addr;
    regs.rax = syscall::SYS_GETPID;

    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    // Verify guest stored updated xmm0 into guest memory.
    let mem_xmm0 = read_host_bytes(data_reg.base, 0, 16);
    let expected_lane0 = 0x102au64;
    let expected_lane1 = 0x2099u64;
    assert_eq!(
        u64::from_le_bytes(mem_xmm0[0..8].try_into().unwrap()),
        expected_lane0
    );
    assert_eq!(
        u64::from_le_bytes(mem_xmm0[8..16].try_into().unwrap()),
        expected_lane1
    );

    // Verify get_fp_state sees exact updated xmm0 and preserved xmm1/xmm7/xmm15.
    let mut fp_out_bytes = vec![0u8; FP_BUF];
    dyn_plat
        .get_fp_state(vcpu, &mut fp_out_bytes)
        .expect("get_fp_state after run #1");
    let fp_out = FpState::from_le_bytes(fp_out_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap());
    assert_eq!(fp_out.xmm_space[0], [expected_lane0, expected_lane1]);
    assert_eq!(fp_out.xmm_space[1], fp_in.xmm_space[1]);
    assert_eq!(fp_out.xmm_space[7], fp_in.xmm_space[7]);
    assert_eq!(fp_out.xmm_space[15], fp_in.xmm_space[15]);

    // Verify an intervening protect() + second run() preserves live SSE state without set_fp_state.
    dyn_plat
        .protect(space, GuestRange::new(data_addr, PAGE_SIZE), Prot::READ)
        .expect("protect data RO");
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    dyn_plat
        .get_fp_state(vcpu, &mut fp_out_bytes)
        .expect("get_fp_state after run #2");
    let fp_out2 = FpState::from_le_bytes(fp_out_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap());
    assert_eq!(
        fp_out2.xmm_space[0],
        [expected_lane0 + 0x2a, expected_lane1 + 0x99]
    );
    assert_eq!(fp_out2.xmm_space[7], fp_in.xmm_space[7]);
    assert_eq!(fp_out2.xmm_space[15], fp_in.xmm_space[15]);

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_fault_addresses_and_synchronous_signals() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
    let code_addr = 0x0000_0000_0040_0000u64;

    // Snippet layout inside code page:
    //   +0x00: movq (%rdi), %rax   ; 48 8b 07   (data fault)
    //   +0x10: ud2                 ; 0f 0b      (SIGILL)
    //   +0x20: int3                ; cc         (SIGTRAP)
    //   +0x30: xor %edx,%edx; xor %eax,%eax; xor %ecx,%ecx; div %ecx (SIGFPE)
    write_host_bytes(code_reg.base, 0x00, &[0x48, 0x8b, 0x07]);
    write_host_bytes(code_reg.base, 0x10, &[0x0f, 0x0b]);
    write_host_bytes(code_reg.base, 0x20, &[0xcc]);
    write_host_bytes(
        code_reg.base,
        0x30,
        &[0x31, 0xd2, 0x31, 0xc0, 0x31, 0xc9, 0xf7, 0xf1],
    );

    map_page(
        dyn_plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // 1. Unmapped data dereference -> Exit::Fault with exact faulting address.
    let unmapped_data = 0x0000_0000_1234_5678u64;
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0070_0000);
    regs.rdi = unmapped_data;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_data,
            access: Access::UNKNOWN,
        })
    );
    assert_eq!(regs.rip, code_addr);

    // 2. Unmapped instruction fetch -> Exit::Fault with Access::UNKNOWN
    //    (matching caps().precise_fault_access == false).
    let unmapped_pc = 0x0000_0000_2345_6000u64;
    regs.rip = unmapped_pc;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_pc,
            access: Access::UNKNOWN,
        })
    );

    // 3. ud2 -> Exit::Signal(SIGILL) with exact addr.
    regs.rip = code_addr + 0x10;
    match dyn_plat.run(vcpu, space, &mut regs).expect("run ud2") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert!(
                info.code > 0,
                "expected kernel si_code > 0, got {}",
                info.code
            );
            assert_eq!(info.addr, code_addr + 0x10);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 4. int3 -> Exit::Signal(SIGTRAP).
    regs.rip = code_addr + 0x20;
    match dyn_plat.run(vcpu, space, &mut regs).expect("run int3") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(
                info.code > 0,
                "expected kernel si_code > 0, got {}",
                info.code
            );
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr + 0x21);

    // 5. div by zero -> Exit::Signal(SIGFPE).
    regs.rip = code_addr + 0x30;
    match dyn_plat.run(vcpu, space, &mut regs).expect("run div0") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGFPE);
            assert!(info.code > 0);
            assert_eq!(info.addr, code_addr + 0x36);
        }
        other => panic!("expected Exit::Signal(SIGFPE), got {other:?}"),
    }

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_kick_prelatched_inflight_and_thread_pinning() {
    let host = LinuxHost::new();
    let plat = Arc::new(PtracePlatform::new().expect("PtracePlatform::new"));

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc shared counter");
    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;

    // +0x00: incq %rbx    ; 48 ff c3  (incremented first so counter > 0 => rbx > 0)
    // +0x03: incq (%rdi)  ; 48 ff 07  (shared-memory progress counter visible to host)
    // +0x06: jmp -8       ; eb f8     (loops tightly at +0x00..+0x08)
    // +0x08: syscall      ; 0f 05
    write_host_bytes(
        code_reg.base,
        0x00,
        &[0x48, 0xff, 0xc3, 0x48, 0xff, 0x07, 0xeb, 0xf8],
    );
    write_host_bytes(code_reg.base, 0x08, &[0x0f, 0x05]);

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
    .expect("map shared counter");

    // 1. Cross-thread pinning check (vcpu_thread_movable == false).
    assert!(!plat.caps().vcpu_thread_movable);
    let plat_other = Arc::clone(&plat);
    let cross_thread_res = thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_addr + 8, 0x60_0000);
        let run_err = plat_other.run(vcpu, space, &mut regs);
        let mut fp = vec![0u8; FP_BUF];
        let get_fp_err = plat_other.get_fp_state(vcpu, &mut fp);
        let set_fp_err = plat_other.set_fp_state(vcpu, &fp);
        let destroy_err = plat_other.destroy_vcpu(vcpu);
        (run_err, get_fp_err, set_fp_err, destroy_err)
    })
    .join()
    .expect("join cross-thread check");
    assert_eq!(cross_thread_res.0, Err(PlatformError::InvalidArgument));
    assert_eq!(cross_thread_res.1, Err(PlatformError::InvalidArgument));
    assert_eq!(cross_thread_res.2, Err(PlatformError::InvalidArgument));
    assert_eq!(cross_thread_res.3, Err(PlatformError::InvalidArgument));

    // 2. Pre-latched kick BEFORE run() must return Exit::Kicked immediately without touching regs.
    plat.kick(vcpu).expect("pre-latched kick");
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
    regs.rdi = data_addr;
    regs.rbx = 42;
    let pre_exit = plat.run(vcpu, space, &mut regs).expect("pre-latched run");
    assert_eq!(pre_exit, Exit::Kicked);
    assert_eq!(regs.rbx, 42, "pre-latched kick must not execute guest code");
    assert_eq!(regs.rip, code_addr);

    // 3. In-flight cross-thread kick synchronized deterministically via shared memory
    //    (zero timer/sleep assumptions): kicker waits until guest increments shared
    //    counter > 0 before issuing kick(), proving guest code ran in-flight.
    let counter_addr = data_reg.base;
    // SAFETY: `data_reg.base` is a page-aligned shared memfd page alive across `kicker.join()`.
    unsafe {
        (*(counter_addr as *const AtomicU64)).store(0, Ordering::Release);
    }
    let plat_kicker = Arc::clone(&plat);
    let kicker = thread::spawn(move || {
        // SAFETY: `counter_addr` stays mapped in `host` until after `kicker.join()`.
        let counter = unsafe { &*(counter_addr as *const AtomicU64) };
        // Kicks after the deadline too: `run` then returns and the `rbx` check below fails.
        let deadline = Instant::now() + Duration::from_secs(5);
        while counter.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        plat_kicker.kick(vcpu).expect("in-flight kick");
    });

    regs.rdi = data_addr;
    regs.rbx = 0;
    regs.rip = code_addr;
    let t0 = Instant::now();
    let inflight_exit = plat.run(vcpu, space, &mut regs).expect("in-flight run");
    let elapsed = t0.elapsed();
    kicker.join().expect("join kicker");

    assert_eq!(inflight_exit, Exit::Kicked);
    assert!(
        elapsed < Duration::from_secs(2),
        "in-flight kick took too long: {elapsed:?}"
    );
    assert!(
        regs.rbx > 0,
        "guest loop must have executed before kick (rbx={})",
        regs.rbx
    );
    assert!(
        regs.rip >= code_addr && regs.rip < code_addr + 8,
        "guest rip {:#x} should remain inside loop",
        regs.rip
    );

    // 4. Subsequent run executes normally without any phantom second kick.
    regs.rip = code_addr + 8;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // 5. Repeated tight kick/resume cycles verify zero lost wakeups and zero phantom kicks.
    for _ in 0..20 {
        let p = Arc::clone(&plat);
        let ready = Arc::new(AtomicBool::new(false));
        let ready_k = Arc::clone(&ready);
        let t = thread::spawn(move || {
            while !ready_k.load(Ordering::Acquire) {
                thread::yield_now();
            }
            p.kick(vcpu).expect("tight kick");
        });
        regs.rip = code_addr;
        ready.store(true, Ordering::Release);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        t.join().expect("join tight kicker");

        // Follow-up syscall run must not observe a phantom duplicate kick.
        regs.rip = code_addr + 8;
        regs.rax = syscall::SYS_GETPID;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_gp_fault_classified_as_signal_not_fault() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let code_addr = 0x0000_0000_0040_0000u64;

    // +0x00: hlt                 ; f4          (privileged instruction -> #GP, SIGSEGV/SI_KERNEL)
    // +0x10: movq (%rdi), %rax   ; 48 8b 07    (non-canonical addr -> #GP, SIGSEGV/SI_KERNEL)
    write_host_bytes(code_reg.base, 0x00, &[0xf4]);
    write_host_bytes(code_reg.base, 0x10, &[0x48, 0x8b, 0x07]);
    map_page(
        &plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // 1. Privileged `hlt` must surface as Exit::Signal(SIGSEGV, SI_KERNEL), NOT Exit::Fault.
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0050_0000);
    match plat.run(vcpu, space, &mut regs).expect("run hlt") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGSEGV);
            assert_eq!(info.code, SI_KERNEL);
        }
        other => panic!("expected Exit::Signal(SIGSEGV, SI_KERNEL) for hlt, got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr);

    // 2. Non-canonical memory reference also raises #GP (SIGSEGV/SI_KERNEL) -> Exit::Signal.
    // Use an address non-canonical on BOTH 4-level (LA48) and 5-level (LA57) x86-64 paging
    // (bits 56..63 != sign-extension of bit 56; `1 << 48` is canonical on LA57 hosts).
    regs.rip = code_addr + 0x10;
    regs.rdi = 0x1000_0000_0000_0000;
    match plat.run(vcpu, space, &mut regs).expect("run non-canonical") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGSEGV);
            assert_eq!(info.code, SI_KERNEL);
        }
        other => {
            panic!("expected Exit::Signal(SIGSEGV, SI_KERNEL) for non-canonical, got {other:?}")
        }
    }
    assert_eq!(regs.rip, code_addr + 0x10);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_singlestep_via_eflags_tf() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let code_addr = 0x0000_0000_0040_0000u64;

    // +0x00: nop            ; 90             (1 byte, rip -> +0x01)
    // +0x01: addq $7, %rax  ; 48 83 c0 07    (4 bytes, rip -> +0x05)
    // +0x05: syscall        ; 0f 05          (2 bytes, rip -> +0x07)
    write_host_bytes(
        code_reg.base,
        0x00,
        &[0x90, 0x48, 0x83, 0xc0, 0x07, 0x0f, 0x05],
    );
    map_page(
        &plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0050_0000);
    regs.rax = 100;
    regs.eflags |= eflags::TF;

    // Step 1: single-step across `nop` -> Exit::Signal(SIGTRAP), rip == code_addr + 1.
    match plat.run(vcpu, space, &mut regs).expect("singlestep #1") {
        Exit::Signal(info) => assert_eq!(info.signo, SIGTRAP),
        other => panic!("expected Exit::Signal(SIGTRAP) on singlestep #1, got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr + 1);
    assert_eq!(regs.rax, 100);

    // Step 2: single-step across `addq $7, %rax` -> Exit::Signal(SIGTRAP), rip == code_addr + 5.
    regs.eflags |= eflags::TF;
    match plat.run(vcpu, space, &mut regs).expect("singlestep #2") {
        Exit::Signal(info) => assert_eq!(info.signo, SIGTRAP),
        other => panic!("expected Exit::Signal(SIGTRAP) on singlestep #2, got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr + 5);
    assert_eq!(regs.rax, 107);

    // Step 3: clear TF and run normally -> hits `syscall`.
    regs.eflags &= !eflags::TF;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, 107);
    assert_eq!(regs.rax, 107);
    assert_eq!(regs.rip, code_addr + 7);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_reset_vcpu_returns_unsupported_and_leaves_vcpu_unchanged() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry");
    let p: &dyn Platform = &plat;

    let space = p.new_address_space().expect("new_address_space");
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    // `mov eax, 39 (SYS_getpid); syscall`
    write_host_bytes(
        code_reg.base,
        0,
        &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );
    let code_va = 0x0000_0000_0040_0000u64;
    map_page(p, space, code_reg.id, code_va, Prot::READ.union(Prot::EXEC)).expect("map code");

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    // Default trait impl returns Unsupported before first run without altering the vCPU.
    assert_eq!(p.reset_vcpu(vcpu), Err(PlatformError::Unsupported));

    let mut fp_in = FpState::default();
    fp_in.xmm_space[0] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    p.set_fp_state(vcpu, &fx_image(p, &fp_in))
        .expect("set_fp_state");

    let mut regs = X86_64::init_user_regs(code_va, 0x0000_0000_0060_0000);
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Latched kick and FP state must remain intact after Unsupported reset_vcpu.
    p.kick(vcpu).expect("kick");
    assert_eq!(p.reset_vcpu(vcpu), Err(PlatformError::Unsupported));

    let mut fp_out = [0u8; FP_BUF];
    p.get_fp_state(vcpu, &mut fp_out).expect("get_fp_state");
    let fixed: &[u8; FpState::FXSAVE_SIZE] = fp_out[..FpState::FXSAVE_SIZE].try_into().unwrap();
    assert_eq!(
        FpState::from_le_bytes(fixed).xmm_space[0],
        fp_in.xmm_space[0]
    );

    let mut regs2 = X86_64::init_user_regs(code_va, 0x0000_0000_0060_0000);
    assert_eq!(p.run(vcpu, space, &mut regs2), Ok(Exit::Kicked));
    assert_eq!(p.run(vcpu, space, &mut regs2), Ok(Exit::Syscall));

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_reg.id).expect("release code");
}
