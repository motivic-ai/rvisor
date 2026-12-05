use crate::harness::*;

#[test]
fn systrap_x86_64_quiesce_normal_parked_vcpus_succeeds_and_resumes() {
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));

    assert_eq!(
        plat.quiesce(SpaceId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space = plat.new_address_space().expect("new_address_space");
    // Fresh space with slot 0 parked passes quiesce immediately.
    plat.quiesce(space).expect("quiesce fresh space");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00d0_0000u64;
    let stack0_va = 0x00d1_0000u64;
    let stack1_va = 0x00d2_0000u64;

    // `mov eax, 39 (SYS_getpid); syscall; jmp 0`
    write_region_bytes(
        mem.base,
        0,
        &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7],
    );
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
        stack0_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack0");
    map_backing(
        plat.as_ref(),
        space,
        stack1_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack1");

    let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu 0");
    let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu 1");

    // Run both vCPUs so at least one (and potentially two) vCPU threads are active, then
    // verify `quiesce` succeeds and both vCPUs resume cleanly afterwards.
    let barrier = Arc::new(Barrier::new(2));
    let p0 = Arc::clone(&plat);
    let b0 = Arc::clone(&barrier);
    let h0 = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, stack0_va + 0x800);
        b0.wait();
        assert_eq!(p0.run(v0, space, &mut regs), Ok(Exit::Syscall));
        regs
    });
    let p1 = Arc::clone(&plat);
    let b1 = Arc::clone(&barrier);
    let h1 = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, stack1_va + 0x800);
        b1.wait();
        assert_eq!(p1.run(v1, space, &mut regs), Ok(Exit::Syscall));
        regs
    });
    let mut regs0 = h0.join().expect("join v0");
    let mut regs1 = h1.join().expect("join v1");

    let t0 = Instant::now();
    plat.quiesce(space).expect("quiesce after runs");
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "quiesce on parked vCPUs took {:?}",
        t0.elapsed()
    );

    // Resume both vCPUs after quiesce to verify spin_hint and state remain healthy.
    assert_eq!(plat.run(v0, space, &mut regs0), Ok(Exit::Syscall));
    assert_eq!(plat.run(v1, space, &mut regs1), Ok(Exit::Syscall));

    plat.destroy_vcpu(v0).expect("destroy v0");
    plat.destroy_vcpu(v1).expect("destroy v1");
    plat.destroy_address_space(space).expect("destroy space");
    host.release_region(mem.id).expect("free backing");
}

/// Adversarial test (#417): a hostile guest forges `STATE_STUB_EXIT` + `EXIT_SYSCALL`
/// directly in its guest-writable `VcpuShm` page and keeps spinning in guest code.
/// `Platform::run` returns `Ok(Exit::Syscall)` based on SHM, but `quiesce(space)` queries
/// the Linux kernel via `/proc/<pid>/task/<tid>/syscall`, detects the thread is still
/// running rather than blocked in `SYS_futex(FUTEX_WAIT, &slot.state, ...)`, kills and
/// reaps the stub process fail-closed, and returns `Err(PlatformError::Backend(EIO))`.
#[test]
fn systrap_x86_64_quiesce_catches_forged_stub_exit_and_kills_stub() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    let layout = plat.debug_stub_layout(space).expect("debug_stub_layout");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00d4_0000u64;
    let stack_va = 0x00d5_0000u64;

    // Hostile guest payload (`rdi = slot 0 VcpuShm VA`):
    //   mov dword ptr [rdi + 0x80], 1   ; sig_exit_kind = EXIT_SYSCALL (1)
    //   mov eax, 4                      ; STATE_STUB_EXIT (4)
    //   xchg dword ptr [rdi], eax       ; publish forged STATE_STUB_EXIT
    //   .spin: pause; jmp .spin         ; keep executing guest code!
    write_region_bytes(
        mem.base,
        0,
        &[
            0xc7, 0x87, 0x80, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, // mov [rdi+0x80], 1
            0xb8, 0x04, 0x00, 0x00, 0x00, // mov eax, 4
            0x87, 0x07, // xchg [rdi], eax
            0xf3, 0x90, // pause
            0xeb, 0xfc, // jmp -4
        ],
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

    let mut regs = X86_64::init_user_regs(code_va, stack_va + 0x800);
    regs.rdi = layout.vcpu_shm_addr;
    // Warden sees forged `STATE_STUB_EXIT` + `EXIT_SYSCALL` and returns from `run()`.
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    // `quiesce(space)` must detect the still-running thread from the kernel, kill and
    // reap the stub fail-closed, and return `EIO`.
    assert_eq!(
        plat.quiesce(space),
        Err(PlatformError::Backend(Errno::EIO.raw()))
    );

    // Verify the stub process is gone (`kill(pid, 0)` fails with ESRCH).
    // SAFETY: Signal 0 only probes process existence.
    let rc = unsafe { kill(stub_pid, 0) };
    assert_ne!(rc, 0, "compromised stub pid {stub_pid} must be dead");

    plat.destroy_vcpu(vcpu).expect("destroy vcpu");
    let _ = plat.destroy_address_space(space);
    host.release_region(mem.id).expect("free backing");
}
