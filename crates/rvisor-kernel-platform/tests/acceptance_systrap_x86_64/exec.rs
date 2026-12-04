use crate::harness::*;

#[test]
fn systrap_x86_64_syscall_trap_regs_tls_and_thread_movability() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry(Arc::clone(&registry))
            .expect("create SeccompTrapPlatform with isolated BackingRegistry"),
    );
    assert_eq!(plat.config(), SeccompTrapConfig::default());
    assert!(Arc::ptr_eq(&plat.registry(), &registry));
    let dyn_plat: &dyn Platform = plat.as_ref();

    // Verify PlatformCaps and dirty tracking contract.
    let caps = dyn_plat.caps();
    assert_eq!(caps.arch, ArchKind::X86_64);
    assert!(!caps.cpu_feature_masking);
    assert!(!caps.native_dirty_tracking);
    assert!(caps.precise_fault_access);
    assert!(caps.device_mapping);
    assert!(caps.vcpu_thread_movable);
    // The host's XSAVE layout (FXSAVE without XSAVE); checked in detail in xsave_fp_state.rs.
    assert!(
        caps.fp_state == FXSAVE_FP_LAYOUT
            || (caps.fp_state.align == 64 && caps.fp_state.size >= 576)
    );
    assert_eq!(dyn_plat.layout(), X86_64_LAYOUT);
    assert_eq!(
        dyn_plat.set_dirty_tracking(true),
        Err(PlatformError::Unsupported)
    );
    assert_eq!(dyn_plat.take_dirty(), None);

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    // Verify stub process starts with ZERO mappings below X86_64_LAYOUT.stub_reserved.start
    // and ONLY fds 3 (STUB_SOCK_FD) and 4 (MM reply memfd) open (no leaked fds 0, 1, 2 or parent fds).
    let stub_pid = plat.stub_pid(space).expect("stub pid");
    let maps = fs::read_to_string(format!("/proc/{stub_pid}/maps")).expect("read stub maps");
    for line in maps.lines() {
        let range = line.split_whitespace().next().unwrap_or("");
        if let Some((lo_hex, _)) = range.split_once('-') {
            let lo = u64::from_str_radix(lo_hex, 16).unwrap_or(0);
            if lo < X86_64_LAYOUT.stub_reserved.end {
                assert!(
                    lo >= X86_64_LAYOUT.stub_reserved.start,
                    "stub mapping outside stub_reserved before Platform::map: {line}"
                );
            }
        }
    }
    let mut open_fds: Vec<String> = fs::read_dir(format!("/proc/{stub_pid}/fd"))
        .expect("read stub /proc/fd")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    open_fds.sort();
    assert_eq!(
        open_fds,
        vec!["3".to_owned(), "4".to_owned()],
        "stub must close fds 0, 1, 2 and all inherited warden fds (3 = socket, 4 = MM reply memfd)"
    );

    // Allocate 3 guest pages: code (0x10_0000), stack (0x11_0000), TLS (0x12_0000).
    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0010_0000u64;
    let stack_va = 0x0011_0000u64;
    let tls_va = 0x0012_0000u64;

    // Place a sentinel value at TLS + 0x18.
    let tls_magic = 0x0123_4567_89ab_cdefu64;
    write_region_u64(mem.base, 2 * PAGE_SIZE as usize + 0x18, tls_magic);

    // Guest code:
    //   mov rbx, qword ptr fs:[0x18]  (64 48 8b 1c 25 18 00 00 00)
    //   syscall                       (0f 05)
    //   add rax, rbx                  (48 01 d8)
    //   mov rdi, rax                  (48 89 c7)
    //   mov eax, 60                   (b8 3c 00 00 00)  ; SYS_EXIT
    //   syscall                       (0f 05)
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x64, 0x48, 0x8b, 0x1c, 0x25, 0x18, 0x00, 0x00, 0x00,
        0x0f, 0x05,
        0x48, 0x01, 0xd8,
        0x48, 0x89, 0xc7,
        0xb8, 0x3c, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0, code);

    map_backing(
        dyn_plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        dyn_plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    map_backing(
        dyn_plat,
        space,
        tls_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.rax = syscall::SYS_WRITE; // 1
    regs.rdi = 0x11;
    regs.rsi = 0x22;
    regs.rdx = 0x33;
    regs.r10 = 0x44;
    regs.r8 = 0x55;
    regs.r9 = 0x66;
    X86_64::set_tls(&mut regs, tls_va);

    // Run vCPU from a DIFFERENT OS thread to verify `vcpu_thread_movable == true`.
    let plat_clone = Arc::clone(&plat);
    let regs_after = std::thread::spawn(move || {
        let mut r = regs;
        let exit1 = plat_clone.run(vcpu, space, &mut r).expect("run 1");
        assert_eq!(exit1, Exit::Syscall);
        assert_eq!(X86_64::syscall_nr(&r), syscall::SYS_WRITE);
        assert_eq!(r.rax, syscall::SYS_WRITE);
        assert_eq!(
            X86_64::syscall_args(&r),
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
        );
        assert_eq!(r.rbx, tls_magic, "guest must read TLS via fs:[0x18]");
        assert_eq!(X86_64::tls(&r), tls_va, "fs_base must be preserved");
        assert_eq!(r.rip, code_va + 11);

        // Return 0x100 from syscall 1 and continue to syscall 2.
        X86_64::set_syscall_ret(&mut r, 0x100);
        let exit2 = plat_clone.run(vcpu, space, &mut r).expect("run 2");
        assert_eq!(exit2, Exit::Syscall);
        assert_eq!(X86_64::syscall_nr(&r), syscall::SYS_EXIT);
        assert_eq!(r.rax, syscall::SYS_EXIT);
        assert_eq!(r.rdi, tls_magic.wrapping_add(0x100));
        assert_eq!(X86_64::tls(&r), tls_va);
        r
    })
    .join()
    .expect("worker thread join");

    assert_eq!(regs_after.rdi, tls_magic.wrapping_add(0x100));

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_fp_state_roundtrip_and_lazy_preservation() {
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat = SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat
            .new_vcpu(&VcpuConfig::default())
            .expect("new_vcpu default");

        // Reject undersized FP buffers.
        let mut small = [0u8; 64];
        assert_eq!(
            plat.get_fp_state(vcpu, &mut small),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            plat.set_fp_state(vcpu, &small),
            Err(PlatformError::InvalidArgument)
        );

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0020_0000u64;
        let stack_va = 0x0021_0000u64;

        // Guest code:
        //   loop:
        //     paddq xmm0, xmm1   (66 0f d4 c1)
        //     mov eax, 39        (b8 27 00 00 00)
        //     syscall            (0f 05)
        //     jmp loop           (eb f3)
        #[rustfmt::skip]
        let code: &[u8] = &[
            0x66, 0x0f, 0xd4, 0xc1,
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
            0xeb, 0xf3,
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

        let mut init_fp = FpState::default_user();
        init_fp.xmm_space[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        init_fp.xmm_space[1] = [0x0000_0000_0000_0010, 0x0000_0000_0000_0020];
        init_fp.xmm_space[15] = [0xfeed_face_dead_beef, 0xcafe_babe_1234_5678];

        plat.set_fp_state(vcpu, &fx_image(&plat, &init_fp))
            .expect("set_fp_state");

        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);

        // Run 1: loads initial FP state into stub signal frame, executes paddq, traps.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out1 = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut out1).expect("get_fp_state 1");
        let fp1 = FpState::from_le_bytes(out1[..FpState::FXSAVE_SIZE].try_into().unwrap());
        assert_eq!(
            fp1.xmm_space[0],
            [
                init_fp.xmm_space[0][0].wrapping_add(init_fp.xmm_space[1][0]),
                init_fp.xmm_space[0][1].wrapping_add(init_fp.xmm_space[1][1]),
            ]
        );
        assert_eq!(fp1.xmm_space[1], init_fp.xmm_space[1]);
        assert_eq!(fp1.xmm_space[15], init_fp.xmm_space[15]);

        // Run 2 (WITHOUT calling set_fp_state): verifies live XMM state stays intact across traps.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out2 = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut out2).expect("get_fp_state 2");
        let fp2 = FpState::from_le_bytes(out2[..FpState::FXSAVE_SIZE].try_into().unwrap());
        assert_eq!(
            fp2.xmm_space[0],
            [
                fp1.xmm_space[0][0].wrapping_add(init_fp.xmm_space[1][0]),
                fp1.xmm_space[0][1].wrapping_add(init_fp.xmm_space[1][1]),
            ]
        );
        assert_eq!(fp2.xmm_space[15], init_fp.xmm_space[15]);

        // Run 3: update FP state while paused.
        let mut updated_fp = fp2;
        updated_fp.xmm_space[0] = [0xaaaa_bbbb_cccc_dddd, 0x1234_5678_9abc_def0];
        plat.set_fp_state(vcpu, &fx_image(&plat, &updated_fp))
            .expect("set_fp_state 3");
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out3 = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut out3).expect("get_fp_state 3");
        let fp3 = FpState::from_le_bytes(out3[..FpState::FXSAVE_SIZE].try_into().unwrap());
        assert_eq!(
            fp3.xmm_space[0],
            [
                updated_fp.xmm_space[0][0].wrapping_add(init_fp.xmm_space[1][0]),
                updated_fp.xmm_space[0][1].wrapping_add(init_fp.xmm_space[1][1]),
            ]
        );

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_x86_64_precise_fault_access_and_signal_info() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0030_0000u64;
    let ro_data_va = 0x0031_0000u64;
    let stack_va = 0x0032_0000u64;

    // Code slots at known offsets:
    //   +0x00: mov rax, [r8]      (49 8b 00)              -> READ fault
    //   +0x10: mov [r8], rax      (49 89 00)              -> WRITE fault
    //   +0x20: ud2                (0f 0b)                 -> SIGILL
    //   +0x30: int3               (cc)                    -> SIGTRAP
    write_region_bytes(mem.base, 0x00, &[0x49, 0x8b, 0x00]);
    write_region_bytes(mem.base, 0x10, &[0x49, 0x89, 0x00]);
    write_region_bytes(mem.base, 0x20, &[0x0f, 0x0b]);
    write_region_bytes(mem.base, 0x30, &[0xcc]);
    // Put a `nop; syscall` on ro_data_va (mapped READ only, NOT EXEC) for EXEC fault.
    write_region_bytes(mem.base, PAGE_SIZE as usize, &[0x90, 0x0f, 0x05]);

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
        ro_data_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map ro_data");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Unmapped READ -> Access::READ
    let unmapped_va = 0x0040_0128u64;
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = unmapped_va;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_va,
            access: Access::READ,
        })
    );
    assert_eq!(regs.rip, code_va);

    // 2. Write to READ-ONLY page -> Access::WRITE
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = ro_data_va + 0x40;
    regs.rax = 0x1234;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_va + 0x40,
            access: Access::WRITE,
        })
    );
    assert_eq!(regs.rip, code_va + 0x10);

    // 3. Instruction fetch from non-executable page -> Access::EXEC
    regs = X86_64::init_user_regs(ro_data_va, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_va,
            access: Access::EXEC,
        })
    );
    assert_eq!(regs.rip, ro_data_va);

    // 4. `ud2` -> Exit::Signal(SIGILL)
    regs = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
    let sig_ill = plat.run(vcpu, space, &mut regs).expect("run ud2");
    match sig_ill {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert_eq!(info.addr, code_va + 0x20);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 5. `int3` -> Exit::Signal(SIGTRAP)
    regs = X86_64::init_user_regs(code_va + 0x30, stack_va + PAGE_SIZE);
    let sig_trap = plat.run(vcpu, space, &mut regs).expect("run int3");
    match sig_trap {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(info.code != 0);
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_map_protect_unmap_and_readonly_file_offset() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0050_0000u64;
    let data_va = 0x0051_0000u64;
    let stack_va = 0x0052_0000u64;

    // +0x00: mov [r8], rax; syscall   (49 89 00 0f 05)
    // +0x10: mov rbx, [r8]; syscall   (49 8b 18 0f 05)
    write_region_bytes(mem.base, 0x00, &[0x49, 0x89, 0x00, 0x0f, 0x05]);
    write_region_bytes(mem.base, 0x10, &[0x49, 0x8b, 0x18, 0x0f, 0x05]);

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
        data_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data RW");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Guest write to RW mapping succeeds and is visible in shared memfd.
    let sentinel = 0xdead_beef_cafe_babeu64;
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    regs.rax = sentinel;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        read_region_u64(mem.base, PAGE_SIZE as usize + 0x80),
        sentinel
    );

    // 2. Synchronous protect -> READ; next guest write faults with Access::WRITE.
    plat.protect(space, GuestRange::new(data_va, PAGE_SIZE), Prot::READ)
        .expect("protect READ");
    regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    regs.rax = 0x9999;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_va + 0x80,
            access: Access::WRITE,
        })
    );
    assert_eq!(
        read_region_u64(mem.base, PAGE_SIZE as usize + 0x80),
        sentinel
    );

    // Reading the READ-protected page still works.
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.rbx, sentinel);

    // 3. Synchronous unmap -> next guest read faults with Access::READ.
    plat.unmap(space, GuestRange::new(data_va, PAGE_SIZE))
        .expect("unmap data");
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_va + 0x80,
            access: Access::READ,
        })
    );

    // 4. Verify `entry.fd_offset + run.offset` on a `RegionKind::PrivateFile` backing
    //    and confirm `MAP_PRIVATE` CoW writes never modify the underlying file on disk.
    let tmp = temp_dir("ro-file");
    let file_path = tmp.path().join("ro.bin");
    let file_magic = 0x1122_3344_5566_7788u64;
    {
        let mut f = File::create(&file_path).expect("create ro file");
        let mut buf = vec![0u8; 3 * PAGE_SIZE as usize];
        buf[2 * PAGE_SIZE as usize..2 * PAGE_SIZE as usize + 8]
            .copy_from_slice(&file_magic.to_le_bytes());
        f.write_all(&buf).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }
    let src_id = host
        .register_readonly_file(File::open(&file_path).expect("open ro"))
        .expect("register_readonly_file");
    let ro_reg = host
        .map_readonly_private(src_id, PAGE_SIZE, 2 * PAGE_SIZE as usize)
        .expect("map_readonly_private with file_offset = PAGE_SIZE");

    // Mapping with run.offset = PAGE_SIZE resolves to file offset 2*PAGE_SIZE.
    map_backing(
        &plat,
        space,
        data_va,
        ro_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map ro private with offset");
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = data_va;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.rbx, file_magic);

    // Writable mapping of `PrivateFile` uses `MAP_PRIVATE` CoW: guest write succeeds
    // privately in the stub while the file on disk remains unmodified.
    map_backing(
        &plat,
        space,
        data_va,
        ro_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map PrivateFile RW CoW");
    regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = data_va;
    regs.rax = 0x9999_8888_7777_6666u64;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    let on_disk = fs::read(&file_path).expect("read back ro.bin");
    assert_eq!(
        u64::from_le_bytes(
            on_disk[2 * PAGE_SIZE as usize..2 * PAGE_SIZE as usize + 8]
                .try_into()
                .unwrap()
        ),
        file_magic,
        "MAP_PRIVATE CoW write must never modify source file on disk"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(src_id).expect("unregister source");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_kick_prelatched_and_inflight() {
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat =
            Arc::new(SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform"));
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0060_0000u64;
        let stack_va = 0x0061_0000u64;

        // +0x00: mov eax, 39; syscall (7B)
        // +0x07: jmp .                (eb fe, infinite loop)
        // +0x09: mov eax, 39; syscall (7B, follow-up syscall after kick)
        #[rustfmt::skip]
        let code: &[u8] = &[
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
            0xeb, 0xfe,
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
        ];
        write_region_bytes(mem.base, 0, code);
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

        // 1. Pre-latched kick before run() must return Exit::Kicked immediately.
        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        plat.kick(vcpu).expect("pre-latched kick");
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        assert_eq!(regs.rip, code_va);

        // Execute first syscall to reach `jmp .`.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.rip, code_va + 7);

        // 2. In-flight kick interrupting `jmp .` from another thread.
        let plat_kicker = Arc::clone(&plat);
        let kicker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            plat_kicker.kick(vcpu).expect("in-flight kick");
        });

        let start = Instant::now();
        let exit = plat.run(vcpu, space, &mut regs).expect("run infinite loop");
        let elapsed = start.elapsed();
        kicker.join().expect("kicker thread join");

        assert_eq!(exit, Exit::Kicked);
        assert_eq!(regs.rip, code_va + 7);
        assert!(
            elapsed < Duration::from_secs(2),
            "in-flight kick took too long: {elapsed:?}"
        );

        // 3. Subsequent run past the loop traps cleanly with no stale KICK_SIG (64).
        regs.rip = code_va + 9;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_x86_64_rule_h2_layout_and_sigreturn_trampoline() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    assert_eq!(plat.layout(), X86_64_LAYOUT);

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let shareable = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let private = host
        .alloc_region(PAGE_SIZE as usize)
        .expect("alloc_region private");

    // Reject private anonymous Host::alloc_region backing.
    assert_eq!(
        map_backing(
            &plat,
            space,
            0x0010_0000,
            private.id,
            0,
            PAGE_SIZE,
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );

    // Reject a Device mapping of an id that was never registered (`device_mmio.rs`
    // covers registered ones).
    assert_eq!(
        plat.map(
            space,
            GuestRange::new(0x0010_0000, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: 0,
                offset: 0,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );

    // Reject low_reserved, stub_reserved, non-trampoline vdso_reserved, unaligned, non-canonical.
    for bad_addr in [
        0x0u64,
        0x1000,
        X86_64_LAYOUT.low_reserved.end - PAGE_SIZE,
        X86_64_LAYOUT.vdso_reserved.start + PAGE_SIZE,
        X86_64_LAYOUT.stub_reserved.start,
        0x0000_7f70_0000_0000,
        X86_64_LAYOUT.stub_reserved.end - PAGE_SIZE,
        0x0000_8000_0000_0000,
        0x0010_0123, // unaligned
    ] {
        assert_eq!(
            map_backing(
                &plat,
                space,
                bad_addr,
                shareable.id,
                0,
                PAGE_SIZE,
                Prot::READ,
            ),
            Err(PlatformError::InvalidAddress),
            "expected InvalidAddress for bad_addr={bad_addr:#x}"
        );
    }

    // Permit exact sigreturn_trampoline_page mapped RX and execute SIGRETURN_TRAMPOLINE.
    write_region_bytes(shareable.base, 0, SIGRETURN_TRAMPOLINE);
    map_backing(
        &plat,
        space,
        X86_64_LAYOUT.sigreturn_trampoline_page,
        shareable.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map sigreturn_trampoline_page");

    let stack_va = 0x0070_0000u64;
    map_backing(
        &plat,
        space,
        stack_va,
        shareable.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(
        X86_64_LAYOUT.sigreturn_trampoline_addr,
        stack_va + PAGE_SIZE,
    );
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_RT_SIGRETURN);
    assert_eq!(regs.rax, syscall::SYS_RT_SIGRETURN);
    assert_eq!(
        regs.rip,
        X86_64_LAYOUT.sigreturn_trampoline_addr + SIGRETURN_TRAMPOLINE.len() as u64
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(private.id).expect("release private");
    host.release_region(shareable.id)
        .expect("release shareable");
}

#[test]
fn systrap_x86_64_clean_stub_reap_on_destroy_and_drop() {
    // PID-reuse-safe reap assertion (m4): verifies `waitpid(pid, WNOHANG) == -1 && ECHILD`,
    // and if `/proc/{pid}/stat` exists (OS PID reuse by another process), checks its ppid != ours.
    fn assert_pid_fully_reaped(pid: i32) {
        let mut status: core::ffi::c_int = 0;
        // SAFETY: `waitpid` with `WNOHANG` checks whether `pid` is still an unreaped child.
        let rc = unsafe {
            waitpid(pid, &raw mut status, 1 /* WNOHANG */)
        };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        assert!(
            rc == -1 && err == Errno::ECHILD.raw(),
            "stub pid {pid} was not reaped: waitpid returned {rc}, errno={err}"
        );

        let our_pid = std::process::id();
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest)
        {
            let mut fields = after_comm.split_whitespace();
            let _state = fields.next();
            if let Some(ppid_str) = fields.next()
                && let Ok(ppid) = ppid_str.parse::<u32>()
            {
                assert_ne!(
                    ppid, our_pid,
                    "stub pid {pid} is still a child of our process: {stat}"
                );
            }
        }
    }

    /// Whether `pid` is still a child of this process (alive or a zombie), without reaping it.
    fn is_our_child(pid: i32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let rest = stat.rsplit_once(')')?.1.to_owned();
                rest.split_whitespace().nth(1)?.parse::<u32>().ok()
            })
            .is_some_and(|ppid| ppid == std::process::id())
    }

    /// Whether our child `pid` has exited (reapable, or already reaped), without reaping it.
    fn exited(pid: i32) -> bool {
        let mut info = [0u64; 16];
        // SAFETY: `waitid(P_PID, pid, &info, WEXITED | WNOHANG | WNOWAIT)` only reads the
        // child's state into the 128-byte `siginfo_t` buffer.
        let rc = unsafe { waitid(1, pid as u32, &raw mut info, 4 | 1 | 0x0100_0000) };
        // `si_pid` is the `i32` at byte offset 16; it stays 0 while the child runs. ECHILD:
        // the destroy's own sweep already reaped it.
        let err = std::io::Error::last_os_error().raw_os_error();
        (rc == 0 && info[2] as u32 as i32 == pid) || (rc == -1 && err == Some(Errno::ECHILD.raw()))
    }

    // 1. destroy_address_space kills the stub at once; the next space creation reaps it
    //    (if the destroy's own sweep did not already).
    let plat = SeccompTrapPlatform::new().expect("create plat 1");
    let space1 = plat.new_address_space().expect("space 1");
    let pid1 = plat.stub_pid(space1).expect("pid 1");
    assert!(std::path::Path::new(&format!("/proc/{pid1}")).exists());
    plat.destroy_address_space(space1).expect("destroy space 1");
    let start = std::time::Instant::now();
    while !exited(pid1) {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "stub pid {pid1} still alive 2 s after destroy"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    // 2. Drop without calling destroy_address_space reaps synchronously.
    let space2 = plat.new_address_space().expect("space 2");
    assert_pid_fully_reaped(pid1);
    let pid2 = plat.stub_pid(space2).expect("pid 2");
    assert!(std::path::Path::new(&format!("/proc/{pid2}")).exists());
    drop(plat);
    assert_pid_fully_reaped(pid2);

    // 3. A storm of create + destroy leaves a bounded number of unreaped stubs at any
    //    time, and none once the platform is dropped.
    let plat = SeccompTrapPlatform::new().expect("create plat 3");
    let mut pids = Vec::new();
    for _ in 0..64 {
        let space = plat.new_address_space().expect("storm space");
        pids.push(plat.stub_pid(space).expect("storm pid"));
        plat.destroy_address_space(space).expect("storm destroy");
        let unreaped = pids.iter().filter(|&&p| is_our_child(p)).count();
        assert!(unreaped <= 9, "{unreaped} destroyed stubs still unreaped");
    }
    let held = plat.new_address_space().expect("space after storm");
    pids.push(plat.stub_pid(held).expect("pid after storm"));
    drop(plat);
    for pid in pids {
        assert_pid_fully_reaped(pid);
    }
}
