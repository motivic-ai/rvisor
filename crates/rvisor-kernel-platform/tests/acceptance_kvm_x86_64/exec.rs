use crate::harness::*;

#[test]
fn kvm_x86_64_syscall_trap_fs_base_tls_and_thread_movability() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);

    // Verify object safety (`&dyn Platform`), PlatformCaps, and Rule H2 layout.
    let dyn_platform: &dyn Platform = &*kvm;
    let caps = dyn_platform.caps();
    assert_eq!(caps.arch, ArchKind::X86_64);
    assert!(caps.cpu_feature_masking);
    assert!(caps.native_dirty_tracking);
    assert!(caps.precise_fault_access);
    assert!(!caps.device_mapping);
    assert!(caps.vcpu_thread_movable);
    assert!(caps.fp_state.size as usize >= FpState::FXSAVE_SIZE);
    assert_eq!(
        caps.fp_state.align,
        if caps.fp_state.size as usize > FpState::FXSAVE_SIZE {
            64
        } else {
            16
        }
    );
    assert_eq!(
        caps.fp_state.feature_mask & XFEATURE_MASK_FPSSE,
        XFEATURE_MASK_FPSSE
    );
    assert_eq!(dyn_platform.layout(), X86_64_LAYOUT);

    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0: code
    //   mov r12, qword ptr fs:[0]   ; 64 4c 8b 24 25 00 00 00 00  (9 bytes)
    //   syscall                     ; 0f 05                       (2 bytes -> RIP = +11)
    //   mov r13, rax                ; 49 89 c5                    (3 bytes)
    //   mov r14, qword ptr fs:[8]   ; 64 4c 8b 34 25 08 00 00 00  (9 bytes)
    //   mov rax, 60                 ; 48 c7 c0 3c 00 00 00        (7 bytes)
    //   syscall                     ; 0f 05                       (2 bytes -> RIP = +32)
    let code: &[u8] = &[
        0x64, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, fs:[0]
        0x0f, 0x05, // syscall #1
        0x49, 0x89, 0xc5, // mov r13, rax
        0x64, 0x4c, 0x8b, 0x34, 0x25, 0x08, 0x00, 0x00, 0x00, // mov r14, fs:[8]
        0x48, 0xc7, 0xc0, 0x3c, 0x00, 0x00, 0x00, // mov rax, 60
        0x0f, 0x05, // syscall #2
    ];
    write_bytes(backing.base, 0, code);

    // Page 1: TLS data
    let tls_val0 = 0x1122_3344_5566_7788u64;
    let tls_val1 = 0xaabb_ccdd_eeff_0011u64;
    write_u64(backing.base, PAGE, tls_val0);
    write_u64(backing.base, PAGE + 8, tls_val1);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let tls_va = 0x0050_0000u64;
    let stack_va = 0x0060_0000u64;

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
        GuestRange::new(tls_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    X86_64::set_tls(&mut regs, tls_va);
    regs.rax = 39; // SYS_getpid
    regs.rdi = 0x1111;
    regs.rsi = 0x2222;
    regs.rdx = 0x3333;
    regs.r10 = 0x4444;
    regs.r8 = 0x5555;
    regs.r9 = 0x6666;

    let exit1 = kvm.run(vcpu, space, &mut regs).expect("run #1");
    assert_eq!(exit1, Exit::Syscall);
    assert_eq!(X86_64::syscall_nr(&regs), 39);
    assert_eq!(regs.rax, 39);
    assert_eq!(
        X86_64::syscall_args(&regs),
        [0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666]
    );
    assert_eq!(regs.r12, tls_val0, "guest %fs:0 read must match TLS page");
    assert_eq!(X86_64::tls(&regs), tls_va, "fs_base must be preserved");
    assert_eq!(regs.rip, code_va + 11);
    assert_eq!(regs.rsp, stack_va + PAGE_SIZE - 8);

    // Move the vCPU to another OS thread and resume across the sysretq fast path.
    X86_64::set_syscall_ret(&mut regs, 0xdead_beef_cafe_1234);
    let kvm_clone = Arc::clone(&kvm);
    let regs_after = std::thread::spawn(move || {
        let exit2 = kvm_clone.run(vcpu, space, &mut regs).expect("run #2");
        assert_eq!(exit2, Exit::Syscall);
        regs
    })
    .join()
    .expect("join worker thread");

    assert_eq!(X86_64::syscall_nr(&regs_after), 60);
    assert_eq!(regs_after.r13, 0xdead_beef_cafe_1234);
    assert_eq!(regs_after.r14, tls_val1);
    assert_eq!(X86_64::tls(&regs_after), tls_va);
    assert_eq!(regs_after.rip, code_va + 32);

    // Verify `prepare_syscall_restart` cleanly exits the sysretq fast path and
    // re-executes the 2-byte `syscall` instruction with `orig_rax`.
    let mut restart_regs = regs_after;
    X86_64::prepare_syscall_restart(&mut restart_regs);
    assert_eq!(restart_regs.rip, code_va + 30);
    assert_eq!(
        kvm.run(vcpu, space, &mut restart_regs)
            .expect("run restarted syscall"),
        Exit::Syscall
    );
    assert_eq!(X86_64::syscall_nr(&restart_regs), 60);
    assert_eq!(restart_regs.rip, code_va + 32);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_concurrent_multi_vcpu_shared_space_isolation() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Code: read `%fs:0` into r12, fault reading `[r12 + 0x100000]` (unmapped),
    // then after host advances RIP past the load, issue `syscall` with rax = r12.
    //   0: mov r12, qword ptr fs:[0]   (64 4c 8b 24 25 00 00 00 00)  9 bytes
    //   9: mov rax, [rdi]              (48 8b 07)                    3 bytes -> #PF(READ)
    //  12: mov rax, r12                (4c 89 e0)                    3 bytes
    //  15: syscall                     (0f 05)                       2 bytes
    let code: &[u8] = &[
        0x64, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, fs:[0]
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0x4c, 0x89, 0xe0, // mov rax, r12
        0x0f, 0x05, // syscall
    ];
    write_bytes(backing.base, 0, code);
    write_u64(backing.base, PAGE, 0xaaaa_1111_2222_3333);
    write_u64(backing.base, 2 * PAGE, 0xbbbb_4444_5555_6666);

    let space = kvm.new_address_space().expect("new_address_space");
    let code_va = 0x0040_0000u64;
    let tls0_va = 0x0050_0000u64;
    let tls1_va = 0x0051_0000u64;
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
        GuestRange::new(tls0_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map tls0");
    kvm.map(
        space,
        GuestRange::new(tls1_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map tls1");

    let vcpu0 = kvm.new_vcpu(&VcpuConfig::default()).expect("vcpu0");
    let vcpu1 = kvm.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    assert_ne!(vcpu0, vcpu1);

    let run_worker = |vcpu: VcpuId, tls_va: u64, fault_va: u64, expect_val: u64| {
        let kvm = Arc::clone(&kvm);
        std::thread::spawn(move || {
            for _ in 0..50 {
                let mut regs = X86_64::init_user_regs(code_va, tls_va);
                X86_64::set_tls(&mut regs, tls_va);
                regs.rdi = fault_va;
                assert_eq!(
                    kvm.run(vcpu, space, &mut regs).expect("fault run"),
                    Exit::Fault {
                        addr: fault_va,
                        access: Access::READ,
                    }
                );
                assert_eq!(regs.r12, expect_val);
                assert_eq!(regs.rip, code_va + 9);
                regs.rip = code_va + 12;
                assert_eq!(
                    kvm.run(vcpu, space, &mut regs).expect("syscall run"),
                    Exit::Syscall
                );
                assert_eq!(X86_64::syscall_nr(&regs), expect_val);
                assert_eq!(X86_64::tls(&regs), tls_va);
            }
        })
    };

    let t0 = run_worker(vcpu0, tls0_va, 0x0080_0000, 0xaaaa_1111_2222_3333);
    let t1 = run_worker(vcpu1, tls1_va, 0x0090_0000, 0xbbbb_4444_5555_6666);
    t0.join().expect("join t0");
    t1.join().expect("join t1");

    kvm.destroy_vcpu(vcpu0).expect("destroy vcpu0");
    kvm.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_fp_state_round_trip_xmm_paddq() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(2 * PAGE).expect("alloc backing");

    // Page 0: SSE instructions operating on preloaded XMM0, XMM1 and memory [rbx]:
    //   movdqu xmm2, [rbx]   ; f3 0f 6f 13
    //   paddq  xmm0, xmm1    ; 66 0f d4 c1
    //   paddq  xmm0, xmm2    ; 66 0f d4 c2
    //   syscall              ; 0f 05
    let code: &[u8] = &[
        0xf3, 0x0f, 0x6f, 0x13, // movdqu xmm2, [rbx]
        0x66, 0x0f, 0xd4, 0xc1, // paddq xmm0, xmm1
        0x66, 0x0f, 0xd4, 0xc2, // paddq xmm0, xmm2
        0x0f, 0x05, // syscall
    ];
    write_bytes(backing.base, 0, code);

    // Page 1: 128-bit memory operand for xmm2
    let mem_lo = 0x0000_0001_0000_0005u64;
    let mem_hi = 0x0000_0002_0000_0007u64;
    write_u64(backing.base, PAGE, mem_lo);
    write_u64(backing.base, PAGE + 8, mem_hi);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0050_0000u64;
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
        GuestRange::new(data_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map data");

    // Reject undersized buffers.
    assert_eq!(
        kvm.set_fp_state(vcpu, &[0u8; 64]),
        Err(PlatformError::InvalidArgument)
    );
    let mut small = [0u8; 64];
    assert_eq!(
        kvm.get_fp_state(vcpu, &mut small),
        Err(PlatformError::InvalidArgument)
    );

    let mut fp_in = FpState::default_user();
    fp_in.xmm_space[0] = [0x0000_0010_0000_0100, 0x0000_0020_0000_0200];
    fp_in.xmm_space[1] = [0x0000_0003_0000_0023, 0x0000_0004_0000_0045];
    fp_in.xmm_space[7] = [0xcafe_babe_1234_5678, 0x9abc_def0_fedc_ba98];
    kvm.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_in))
        .expect("set_fp_state");

    let mut regs = X86_64::init_user_regs(code_va, data_va);
    regs.rbx = data_va;
    regs.rax = 1;

    let exit = kvm.run(vcpu, space, &mut regs).expect("run");
    assert_eq!(exit, Exit::Syscall);

    let mut out_bytes = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut out_bytes)
        .expect("get_fp_state");
    let fp_out = fp_state_from_image(&out_bytes);

    let expect_lo = fp_in.xmm_space[0][0]
        .wrapping_add(fp_in.xmm_space[1][0])
        .wrapping_add(mem_lo);
    let expect_hi = fp_in.xmm_space[0][1]
        .wrapping_add(fp_in.xmm_space[1][1])
        .wrapping_add(mem_hi);
    assert_eq!(fp_out.xmm_space[0], [expect_lo, expect_hi]);
    assert_eq!(fp_out.xmm_space[1], fp_in.xmm_space[1]);
    assert_eq!(fp_out.xmm_space[2], [mem_lo, mem_hi]);
    assert_eq!(fp_out.xmm_space[7], fp_in.xmm_space[7]);
    assert_eq!(fp_out.fcw, FpState::DEFAULT_FCW);
    assert_eq!(fp_out.mxcsr, FpState::DEFAULT_MXCSR);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_precise_pf_fault_access_and_signals() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0: small test snippets at known offsets:
    //   +0x00: mov rax, [rdi]    (48 8b 07)
    //   +0x10: mov [rdi], rax    (48 89 07)
    //   +0x20: ud2               (0f 0b)
    //   +0x30: int3              (cc)
    //   +0x40: xor edx, edx; xor ecx, ecx; div rcx (31 d2 31 c9 48 f7 f1)
    //   +0x50: hlt               (f4) -> #GP from Ring 3
    write_bytes(backing.base, 0x00, &[0x48, 0x8b, 0x07]);
    write_bytes(backing.base, 0x10, &[0x48, 0x89, 0x07]);
    write_bytes(backing.base, 0x20, &[0x0f, 0x0b]);
    write_bytes(backing.base, 0x30, &[0xcc]);
    write_bytes(
        backing.base,
        0x40,
        &[0x31, 0xd2, 0x31, 0xc9, 0x48, 0xf7, 0xf1],
    );
    write_bytes(backing.base, 0x50, &[0xf4]);
    // Page 2 (mapped RW, no EXEC): valid `nop; syscall` bytes so NX causes #PF(EXEC)
    write_bytes(backing.base, 2 * PAGE, &[0x90, 0x0f, 0x05]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let ro_va = 0x0050_0000u64;
    let nx_va = 0x0060_0000u64;
    let unmapped_va = 0x0070_0123u64;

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
        GuestRange::new(ro_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map ro");
    kvm.map(
        space,
        GuestRange::new(nx_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map nx");

    // 1. Unmapped read -> Access::READ
    let mut regs = X86_64::init_user_regs(code_va, nx_va + PAGE_SIZE - 8);
    regs.rdi = unmapped_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("unmapped read"),
        Exit::Fault {
            addr: unmapped_va,
            access: Access::READ,
        }
    );
    assert_eq!(regs.rip, code_va);

    // 2. Write to read-only page -> Access::WRITE
    regs.rip = code_va + 0x10;
    regs.rdi = ro_va + 0x40;
    regs.rax = 0x1234;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ro write"),
        Exit::Fault {
            addr: ro_va + 0x40,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs.rip, code_va + 0x10);

    // 3. Execute non-executable page -> Access::EXEC
    regs.rip = nx_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("nx exec"),
        Exit::Fault {
            addr: nx_va,
            access: Access::EXEC,
        }
    );
    assert_eq!(regs.rip, nx_va);

    // 4. Ring-3 attempt to read supervisor-only Ring-0 kernel VA -> Access::READ
    regs.rip = code_va;
    regs.rdi = 0xffff_8000_0000_0000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("kernel va read"),
        Exit::Fault {
            addr: 0xffff_8000_0000_0000,
            access: Access::READ,
        }
    );

    // 5. `ud2` -> SIGILL (ILL_ILLOPC = 1)
    regs.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ud2"),
        Exit::Signal(SignalInfo {
            signo: SIGILL,
            code: 1,
            addr: code_va + 0x20,
        })
    );

    // 6. `int3` -> SIGTRAP (trap advances RIP past the 1-byte 0xcc instruction)
    regs.rip = code_va + 0x30;
    match kvm.run(vcpu, space, &mut regs).expect("int3") {
        Exit::Signal(sig) => {
            assert_eq!(sig.signo, SIGTRAP);
        }
        other => panic!("expected SIGTRAP from int3, got {other:?}"),
    }
    assert_eq!(regs.rip, code_va + 0x31);

    // 7. `#DE` (div by zero) -> SIGFPE
    regs.rip = code_va + 0x40;
    match kvm.run(vcpu, space, &mut regs).expect("div0") {
        Exit::Signal(sig) => {
            assert_eq!(sig.signo, SIGFPE);
            assert_eq!(sig.addr, code_va + 0x40 + 4); // `div rcx` starts at +0x44
        }
        other => panic!("expected SIGFPE from div0, got {other:?}"),
    }

    // 8. `#GP` (`hlt` in Ring 3) -> SIGSEGV (SI_KERNEL, addr = 0)
    regs.rip = code_va + 0x50;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("hlt #GP"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    // Unused import check guard for BUS_ADRALN (also verify `#AC` if EFLAGS.AC is set):
    // Set EFLAGS.AC (bit 18) and load misaligned qword from `[rdi]` (`ro_va + 1`).
    regs.rip = code_va;
    regs.rdi = ro_va + 1;
    regs.eflags |= rvisor_kernel_arch::x86_64::eflags::AC;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("#AC"),
        Exit::Signal(SignalInfo {
            signo: SIGBUS,
            code: BUS_ADRALN,
            addr: code_va,
        })
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_cross_thread_kick_inflight_and_prelatched() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");

    // Infinite spin loop: `jmp .` (`eb fe`)
    write_bytes(backing.base, 0, &[0xeb, 0xfe]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;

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
    .expect("map spin");

    // 1. Pre-latched kick: calling `kick` BEFORE `run` returns `Exit::Kicked` immediately.
    kvm.kick(vcpu).expect("pre-latched kick");
    let mut regs = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("run after pre-latched kick"),
        Exit::Kicked
    );
    assert_eq!(regs.rip, code_va);

    // 2. In-flight cross-thread kick interrupts `jmp .` promptly.
    let kvm_runner = Arc::clone(&kvm);
    let started = Arc::new(AtomicBool::new(false));
    let started_runner = Arc::clone(&started);
    let runner = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va, code_va);
        started_runner.store(true, Ordering::Release);
        let res = kvm_runner.run(vcpu, space, &mut r);
        (res, r)
    });

    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(20));

    let kick_start = Instant::now();
    kvm.kick(vcpu).expect("in-flight kick");
    let (res, r_after) = runner.join().expect("join kicked runner");
    let elapsed = kick_start.elapsed();
    assert_eq!(res.expect("kicked run"), Exit::Kicked);
    assert_eq!(r_after.rip, code_va);
    assert!(
        elapsed < Duration::from_secs(2),
        "in-flight kick took too long: {elapsed:?}"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

/// Fallback-path injection coverage: exercises `KvmPlatform` with
/// `KVM_CAP_SYNC_REGS` forced disabled (`has_sync_regs == false`) so every
/// vCPU entry/exit takes the `KVM_SET_REGS` / `KVM_GET_REGS` / `KVM_SET_SREGS`
/// ioctl fallback path across syscalls (including back-to-back `use_sysret_fast_path`
/// / `need_sregs_sync == false`), `#PF` (READ/WRITE/EXEC), `fs_base`/`gs_base`
/// TLS updates, multi-space `CR3` switching, in-flight `kick()`, FP state round-trip,
/// and concurrent 2 MiB `PDE_PS` live split/promote quiescing.
#[test]
fn kvm_x86_64_no_sync_regs_ioctl_fallback_full_lifecycle() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let kvm = match KvmPlatform::with_registry_without_sync_regs(Arc::clone(&registry)) {
        Ok(k) => Arc::new(k),
        Err(PlatformError::Unsupported) => {
            eprintln!(
                "skipping kvm_x86_64_no_sync_regs_ioctl_fallback_full_lifecycle: /dev/kvm unavailable"
            );
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry_without_sync_regs error: {e:?}"),
    };
    assert!(
        !kvm.has_sync_regs(),
        "injected KVM instance MUST disable KVM_CAP_SYNC_REGS"
    );

    const PAGE_USIZE: usize = PAGE_SIZE as usize;
    let code_reg = host.alloc_backing(2 * PAGE_USIZE).expect("alloc code");
    let data_reg = host.alloc_backing(2 * PAGE_USIZE).expect("alloc data");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2M huge");
    write_u64(data_reg.base, 0x18, 0xdead_beef_cafe_babe);
    write_u64(data_reg.base, PAGE_USIZE + 0x18, 0x1122_3344_5566_7788);
    write_u64(huge_reg.base, 0, 0xfeed_face_0000_0001);
    write_u64(huge_reg.base, 511 * PAGE_USIZE, 0xfeed_face_0000_0511);

    // Block 0 (+0x00):
    //   1. read fs:[0x18] -> rbx
    //   2. store [rdi] = rbx (#PF(WRITE) on unmapped or RO fault_va)
    //   3. SYS_getpid (39) -> Exit::Syscall #1 (arms `exec.at_sysret_stub = true`)
    //   4. add rax, 1; mov r10, rax; SYS_gettid (186) -> Exit::Syscall #2 via
    //      `need_sregs_sync == false && use_sysret_fast_path` under `!has_sync_regs`
    //   5. mov rax, [rsi] (#PF(READ) on unmapped read_fault_va)
    #[rustfmt::skip]
    let block0: &[u8] = &[
        0x64, 0x48, 0x8b, 0x1c, 0x25, 0x18, 0x00, 0x00, 0x00, // mov rbx, fs:[0x18]
        0x48, 0x89, 0x1f,                                     // mov [rdi], rbx
        0xb8, 0x27, 0x00, 0x00, 0x00,                         // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                                           // syscall
        0x48, 0x83, 0xc0, 0x01,                               // add rax, 1
        0x49, 0x89, 0xc2,                                     // mov r10, rax
        0xb8, 0xba, 0x00, 0x00, 0x00,                         // mov eax, 186 (SYS_gettid)
        0x0f, 0x05,                                           // syscall
        0x48, 0x8b, 0x06,                                     // mov rax, [rsi]
    ];
    // Block 1 (+0x40): tight loop reading huge page ends, incrementing r12, and publishing
    // r12 to `[rcx]` (a host-visible readiness counter outside `huge_va`) for deterministic
    // live split/promote + kick synchronization.
    #[rustfmt::skip]
    let block1: &[u8] = &[
        0x48, 0x8b, 0x06,                   // mov rax, [rsi]
        0x48, 0x8b, 0x1a,                   // mov rbx, [rdx]
        0x49, 0xff, 0xc4,                   // inc r12
        0x4c, 0x89, 0x21,                   // mov [rcx], r12
        0xeb, 0xf2,                         // jmp -14
    ];
    write_bytes(code_reg.base, 0x00, block0);
    write_bytes(code_reg.base, 0x40, block1);

    let space_a = kvm.new_address_space().expect("space_a");
    let space_b = kvm.new_address_space().expect("space_b");
    let vcpu = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let tls_va = 0x0042_0000u64;
    let fault_va = 0x0044_0000u64;
    let read_fault_va = 0x0046_0000u64;
    let huge_va = 0x0060_0000u64; // 2 MiB-aligned

    for (sp, tls_off) in [(space_a, 0u64), (space_b, PAGE_SIZE)] {
        kvm.map(
            sp,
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
            sp,
            GuestRange::new(tls_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: tls_off,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map tls");
    }

    // 1. Space A: fs_base = tls_va -> #PF(WRITE) on unmapped fault_va -> demand-map ->
    //    Syscall #1 (SYS_getpid) -> back-to-back resume on same space (`need_sregs_sync == false`
    //    `use_sysret_fast_path` under `!has_sync_regs`) -> Syscall #2 (SYS_gettid) ->
    //    #PF(READ) on unmapped read_fault_va -> #PF(EXEC) on RW non-exec fault_va.
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.fs_base = tls_va;
    regs.rdi = fault_va;
    regs.rsi = read_fault_va;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run write fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs.rbx, 0xdead_beef_cafe_babe);
    assert_eq!(regs.rip, code_va + 9);

    kvm.map(
        space_a,
        GuestRange::new(fault_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("demand-map fault_va");
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run syscall #1"),
        Exit::Syscall
    );
    assert_eq!(regs.orig_rax, 39);
    assert_eq!(read_u64(code_reg.base, PAGE_USIZE), 0xdead_beef_cafe_babe);

    // Resume `space_a` directly with `rax = 42` so `!has_sync_regs` takes the
    // `need_sregs_sync == false && use_sysret_fast_path` (`ioctl_set_regs` only) branch.
    regs.rax = 42;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run syscall #2"),
        Exit::Syscall
    );
    assert_eq!(regs.orig_rax, 186);
    assert_eq!(
        regs.r10, 43,
        "sysret fast path under !has_sync_regs must deliver updated rax=42"
    );

    // Resume past SYS_gettid to hit `#PF(READ)` on unmapped `read_fault_va`.
    regs.rax = 0;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run read fault"),
        Exit::Fault {
            addr: read_fault_va,
            access: Access::READ,
        }
    );

    // Jump to `fault_va` (mapped READ | WRITE, no EXEC) to verify `#PF(EXEC)` under `!has_sync_regs`.
    regs.rip = fault_va;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run exec fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::EXEC,
        }
    );

    // 2. Space B: CR3 switch + gs_base update + protect RO -> #PF(WRITE) on space_b.
    kvm.map(
        space_b,
        GuestRange::new(fault_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map RO fault_va in space_b");
    let mut regs_b = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs_b.fs_base = tls_va;
    regs_b.gs_base = tls_va + 0x10;
    regs_b.rdi = fault_va;
    assert_eq!(
        kvm.run(vcpu, space_b, &mut regs_b)
            .expect("run space_b RO fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs_b.rbx, 0x1122_3344_5566_7788);
    assert_eq!(regs_b.gs_base, tls_va + 0x10);

    // 3. FP state set/get round-trip under !has_sync_regs.
    let mut fp_in = FpState::default_user();
    fp_in.xmm_space[0] = [0x1357_9bdf_0123_4567, 0x89ab_cdef_fedc_ba98];
    fp_in.xmm_space[15] = [0x2468_ace0_1111_2222, 0x3333_4444_5555_6666];
    kvm.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_in))
        .expect("set_fp_state");
    let mut fp_out_bytes = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut fp_out_bytes)
        .expect("get_fp_state");
    let fp_out = fp_state_from_image(&fp_out_bytes);
    assert_eq!(
        fp_out.xmm_space[0],
        [0x1357_9bdf_0123_4567, 0x89ab_cdef_fedc_ba98]
    );
    assert_eq!(
        fp_out.xmm_space[15],
        [0x2468_ace0_1111_2222, 0x3333_4444_5555_6666]
    );

    // 4. Concurrent 2 MiB PDE_PS live split/promote + Dekker quiesce + in-flight kick under !has_sync_regs.
    let huge_src = MapSource::Extents(ExtentRun {
        region: huge_reg.id,
        offset: 0,
        len: HUGE_2M_U64,
    });
    kvm.map(
        space_a,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 2M huge");
    assert_eq!(kvm.page_table_stats(space_a).expect("stats").huge_pdes, 1);

    // Host-visible guest loop counter at `fault_va + 8` (`code_reg` page 1, offset 8).
    write_u64(code_reg.base, PAGE_USIZE + 8, 0);
    let progress_ptr = (code_reg.base + PAGE_USIZE + 8) as *const AtomicU64;

    struct KickAndJoinGuard {
        kvm: Arc<KvmPlatform>,
        vcpu: VcpuId,
        handle: Option<std::thread::JoinHandle<(Exit, <X86_64 as Arch>::Regs)>>,
    }

    impl Drop for KickAndJoinGuard {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = self.kvm.kick(self.vcpu);
                let _ = h.join();
            }
        }
    }

    let bar = Arc::new(std::sync::Barrier::new(2));
    let kvm_t = Arc::clone(&kvm);
    let bar_t = Arc::clone(&bar);
    let mut runner = KickAndJoinGuard {
        kvm: Arc::clone(&kvm),
        vcpu,
        handle: Some(std::thread::spawn(move || {
            let mut r = X86_64::init_user_regs(code_va + 0x40, 0x0041_0000);
            r.rsi = huge_va;
            r.rdx = huge_va + 511 * PAGE_SIZE;
            r.rcx = fault_va + 8;
            r.r12 = 0;
            bar_t.wait();
            let exit = kvm_t.run(vcpu, space_a, &mut r).expect("run huge loop");
            (exit, r)
        })),
    };
    bar.wait();

    // Wait deterministically until the guest has executed at least one full loop iteration
    // before mutating the 2 MiB huge PDE and issuing `kick()`.
    let wait_start = std::time::Instant::now();
    loop {
        // SAFETY: `progress_ptr` points to 8-byte aligned host memory in `code_reg` page 1.
        let iters = unsafe { (*progress_ptr).load(Ordering::Acquire) };
        if iters > 0 {
            break;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "guest huge-page loop failed to make progress within 5s under !has_sync_regs"
        );
        std::thread::yield_now();
    }

    for i in 0..6 {
        if i % 2 == 0 {
            kvm.protect(
                space_a,
                GuestRange::new(huge_va + 64 * PAGE_SIZE, PAGE_SIZE),
                Prot::READ,
            )
            .expect("live split protect under !has_sync_regs");
        } else {
            kvm.unmap(
                space_a,
                GuestRange::new(huge_va + 64 * PAGE_SIZE, PAGE_SIZE),
            )
            .expect("live split unmap under !has_sync_regs");
        }
        kvm.map(
            space_a,
            GuestRange::new(huge_va, HUGE_2M_U64),
            huge_src,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("live promote under !has_sync_regs");
    }
    kvm.kick(vcpu).expect("kick vcpu under !has_sync_regs");
    let (exit, r_final) = runner
        .handle
        .take()
        .expect("runner handle")
        .join()
        .expect("join runner");
    assert_eq!(exit, Exit::Kicked);
    assert!(r_final.r12 > 0);
    assert_eq!(r_final.rax, 0xfeed_face_0000_0001);
    assert_eq!(r_final.rbx, 0xfeed_face_0000_0511);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space_a).expect("destroy space_a");
    kvm.destroy_address_space(space_b).expect("destroy space_b");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

fn run_repeated_ring3_kicks_case(kvm: Arc<KvmPlatform>) {
    let host = LinuxHost::with_registry(Arc::clone(kvm.registry()));
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(2 * PAGE).expect("alloc data");

    // Tight Ring-3 loop loading `fs:[0]` into `rax`, `gs:[0]` into `rdx`, incrementing `r12`,
    // and publishing `r12` to `[rdi]`:
    //   mov rax, qword ptr fs:[0]   ; 64 48 8b 04 25 00 00 00 00 (9 bytes)
    //   mov rdx, qword ptr gs:[0]   ; 65 48 8b 14 25 00 00 00 00 (9 bytes)
    //   inc r12                     ; 49 ff c4                   (3 bytes)
    //   mov qword ptr [rdi], r12    ; 4c 89 27                   (3 bytes)
    //   jmp -26                     ; eb e6                      (2 bytes)
    write_bytes(
        code_reg.base,
        0x00,
        &[
            0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x65, 0x48, 0x8b, 0x14, 0x25,
            0x00, 0x00, 0x00, 0x00, 0x49, 0xff, 0xc4, 0x4c, 0x89, 0x27, 0xeb, 0xe6,
        ],
    );

    const FS_VAL_A: u64 = 0x1111_2222_3333_4444;
    const GS_VAL_A: u64 = 0x5555_6666_7777_8888;
    const FS_VAL_B: u64 = 0xaaaa_bbbb_cccc_dddd;
    const GS_VAL_B: u64 = 0xeeee_ffff_0000_1111;
    write_u64(data_reg.base, 0x00, FS_VAL_A);
    write_u64(data_reg.base, 0x10, GS_VAL_A);
    write_u64(data_reg.base, 0x20, FS_VAL_B);
    write_u64(data_reg.base, 0x30, GS_VAL_B);
    write_u64(data_reg.base, PAGE, 0);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let tls_va = 0x0050_0000u64;
    let progress_va = 0x0050_1000u64;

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
        GuestRange::new(tls_va, 2 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: 2 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls+progress");

    let mut regs = X86_64::init_user_regs(code_va, code_va);
    regs.rdi = progress_va;
    regs.rsi = 0x1020_3040_5060_7080;
    regs.rbx = 0x0123_4567_89ab_cdef;
    regs.rbp = 0xfedc_ba98_7654_3210;
    regs.r8 = 0x8888_0000_0000_0008;
    regs.r9 = 0x9999_0000_0000_0009;
    regs.r12 = 0;
    regs.r13 = 0xdead_beef_1313_1313;
    regs.r14 = 0xcafe_babe_1414_1414;
    regs.r15 = 0xfeed_face_1515_1515;
    regs.fs_base = tls_va;
    regs.gs_base = tls_va + 0x10;

    let progress_ptr = (data_reg.base + PAGE) as *const AtomicU64;
    let mut prev_r12 = 0u64;
    let mut expected_fs = FS_VAL_A;
    let mut expected_gs = GS_VAL_A;

    for round in 0..12u32 {
        if round == 6 {
            regs.fs_base = tls_va + 0x20;
            regs.gs_base = tls_va + 0x30;
            expected_fs = FS_VAL_B;
            expected_gs = GS_VAL_B;
            // Require at least 2 loop iterations after switching bases so both
            // `fs:[0]` and `gs:[0]` are guaranteed reloaded even if interrupted
            // mid-iteration on the previous kick.
        }
        let target_progress = prev_r12 + 2;
        let expected_fs_base = regs.fs_base;
        let expected_gs_base = regs.gs_base;

        let kvm_t = Arc::clone(&kvm);
        let handle = std::thread::spawn(move || {
            let mut r = regs;
            let exit = kvm_t.run(vcpu, space, &mut r).expect("run ring3 kick loop");
            (exit, r)
        });

        let start = Instant::now();
        loop {
            // SAFETY: `progress_ptr` points to 8-byte aligned host memory in `data_reg`.
            if unsafe { (*progress_ptr).load(Ordering::Acquire) } >= target_progress {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "guest loop stalled on kick round {round} (has_sync_regs={})",
                kvm.has_sync_regs()
            );
            std::thread::yield_now();
        }

        kvm.kick(vcpu).expect("kick vcpu");
        let (exit, next_regs) = handle.join().expect("join vcpu");
        assert_eq!(exit, Exit::Kicked, "round {round}");
        assert!(
            next_regs.r12 >= target_progress,
            "round {round}: r12 did not advance ({} < {target_progress})",
            next_regs.r12
        );
        assert_eq!(next_regs.rax, expected_fs, "round {round}: fs:[0] mismatch");
        assert_eq!(next_regs.rdx, expected_gs, "round {round}: gs:[0] mismatch");
        assert_eq!(
            next_regs.fs_base, expected_fs_base,
            "round {round}: fs_base"
        );
        assert_eq!(
            next_regs.gs_base, expected_gs_base,
            "round {round}: gs_base"
        );
        assert_eq!(next_regs.rdi, progress_va);
        assert_eq!(next_regs.rsi, 0x1020_3040_5060_7080);
        assert_eq!(next_regs.rbx, 0x0123_4567_89ab_cdef);
        assert_eq!(next_regs.rbp, 0xfedc_ba98_7654_3210);
        assert_eq!(next_regs.r8, 0x8888_0000_0000_0008);
        assert_eq!(next_regs.r9, 0x9999_0000_0000_0009);
        assert_eq!(next_regs.r13, 0xdead_beef_1313_1313);
        assert_eq!(next_regs.r14, 0xcafe_babe_1414_1414);
        assert_eq!(next_regs.r15, 0xfeed_face_1515_1515);

        prev_r12 = next_regs.r12;
        regs = next_regs;
    }

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_repeated_ring3_kicks_preserve_state_and_advance() {
    let Some(kvm_sync) = try_kvm() else {
        return;
    };
    run_repeated_ring3_kicks_case(Arc::new(kvm_sync));

    let kvm_no_sync =
        KvmPlatform::with_registry_without_sync_regs(Arc::new(BackingRegistry::new()))
            .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_repeated_ring3_kicks_case(Arc::new(kvm_no_sync));
}
