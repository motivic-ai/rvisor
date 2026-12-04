use crate::harness::*;

/// Destroying or dropping never-run address spaces whose pipelined slot-0 vCPU thread may
/// still be booting (or already parked at `STATE_STUB_READY`) leaves zero unreaped
/// children/zombies and zero leaked file descriptors.
#[test]
fn systrap_x86_64_pipelined_slot0_destroy_before_run_leaves_zero_leaks() {
    const HELPER_ENV: &str = "RVISOR_SYSTRAP_SLOT0_LEAK_HELPER";
    const PR_SET_CHILD_SUBREAPER: core::ffi::c_int = 36;

    if std::env::var_os(HELPER_ENV).is_none() {
        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "reset_and_pool::systrap_x86_64_pipelined_slot0_destroy_before_run_leaves_zero_leaks",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated subreaper helper");
        let mut guard = ChildGuard(Some(child));
        let status = guard
            .0
            .as_mut()
            .expect("child")
            .wait()
            .expect("wait helper");
        guard.0 = None;
        assert!(
            status.success(),
            "subreaper leak-check helper failed: {status}"
        );
        return;
    }

    fn count_self_fds() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .filter_map(Result::ok)
            .count()
    }

    // Become a subreaper so any leaked or reparented descendant is caught by waitpid(-1).
    // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)` takes integer arguments.
    let rc = unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    assert_eq!(rc, 0, "PR_SET_CHILD_SUBREAPER failed");

    // Warm up process-global singletons (sealed code memfd, raw-cloned spawner) once
    // before recording the baseline fd count.
    drop(SeccompTrapPlatform::new().expect("warmup platform"));
    let fds_before = count_self_fds();

    {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let mem = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc_backing");

        // 32 never-run spaces mixing immediate destroy, destroy after map, and brief-delay
        // destroy so slot 0 is hit both in-flight and parked at STATE_STUB_READY.
        for i in 0..32usize {
            let space = plat.new_address_space().expect("new_address_space");
            match i % 3 {
                0 => {}
                1 => {
                    map_backing(
                        &plat,
                        space,
                        0x0040_0000,
                        mem.id,
                        0,
                        PAGE_SIZE,
                        Prot::READ.union(Prot::EXEC),
                    )
                    .expect("map");
                }
                _ => {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            plat.destroy_address_space(space)
                .expect("destroy_address_space");
        }

        // 4 more never-run spaces cleaned up via `drop(plat)`.
        for _ in 0..4 {
            let _space = plat.new_address_space().expect("held space");
        }

        drop(plat);
        host.release_region(mem.id).expect("release_region");
    }

    // Zero remaining children or zombies under this subreaper.
    let mut status: core::ffi::c_int = 0;
    // SAFETY: `waitpid(-1, &mut status, WNOHANG)` checks for any remaining child process.
    let wrc = unsafe {
        waitpid(-1, &raw mut status, 1 /* WNOHANG */)
    };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    assert!(
        wrc == -1 && err == Errno::ECHILD.raw(),
        "leaked child/zombie remained after destroy/drop: waitpid(-1)={wrc}, errno={err}"
    );

    let fds_after = count_self_fds();
    assert_eq!(
        fds_after, fds_before,
        "file descriptor leak: before={fds_before}, after={fds_after}"
    );
}

/// Racing slot-0 first-run adoption against concurrent slot-1 creation and `BOOT_SIG`
/// delivery across 16 fresh address spaces must never lose `BOOT_SIG` or hang.
#[test]
fn systrap_x86_64_pipelined_slot0_concurrent_first_run_and_slot1_creation() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat"));
    let mem = host
        .alloc_backing(PAGE_SIZE as usize)
        .expect("alloc_backing");
    // `mov eax, 39 (SYS_GETPID); syscall`
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    write_region_bytes(mem.base, 0, &code);

    const CODE_VA: u64 = 0x0040_0000;
    const STACK_TOP: u64 = 0x7eff_ff00_0000;

    for round in 0..16usize {
        let space = plat.new_address_space().expect("new_address_space");
        map_backing(
            plat.as_ref(),
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu_a = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_a");
        let vcpu_b = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_b");
        let barrier = Arc::new(Barrier::new(2));

        let spawn_runner = |vcpu: VcpuId| {
            let plat = Arc::clone(&plat);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                barrier.wait();
                let exit = plat.run(vcpu, space, &mut regs);
                (exit, regs.orig_rax)
            })
        };

        let ha = spawn_runner(vcpu_a);
        let hb = spawn_runner(vcpu_b);
        let (exit_a, nr_a) = ha.join().expect("thread A panicked");
        let (exit_b, nr_b) = hb.join().expect("thread B panicked");

        assert_eq!(exit_a, Ok(Exit::Syscall), "round {round}: vcpu_a exit");
        assert_eq!(nr_a, syscall::SYS_GETPID, "round {round}: vcpu_a orig_rax");
        assert_eq!(exit_b, Ok(Exit::Syscall), "round {round}: vcpu_b exit");
        assert_eq!(nr_b, syscall::SYS_GETPID, "round {round}: vcpu_b orig_rax");

        plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
        plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
    }

    drop(plat);
    host.release_region(mem.id).expect("release_region");
}

// ---------------------------------------------------------------------------
// Platform::reset_vcpu acceptance tests (x86-64 SeccompTrapPlatform)
// ---------------------------------------------------------------------------

mod systrap_reset_helpers {
    use crate::harness::*;

    pub const CODE_VA: u64 = 0x0000_0000_0040_0000;
    pub const STACK_VA: u64 = 0x0000_0000_0050_0000;
    pub const STACK_TOP: u64 = STACK_VA + PAGE_SIZE - 8;
    pub const OUT_VA: u64 = 0x0000_0000_0060_0000;
    pub const TLS_FS_VA: u64 = 0x0000_0000_0070_0000;
    pub const TLS_GS_VA: u64 = 0x0000_0000_0071_0000;

    /// `mov eax, 39 (SYS_getpid); syscall`
    pub const CODE_GETPID: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];

    /// Task A: load `ds`/`es = 0x2b (USER_DS)`, zero `fs`/`gs` (clearing hardware bases),
    /// set `DF=1` and `AC=1`, then `syscall`.
    #[rustfmt::skip]
    pub const CODE_TASK_A: [u8; 32] = [
        0x66, 0xb8, 0x2b, 0x00,             // mov ax, 0x2b (USER_DS)
        0x8e, 0xd8,                         // mov ds, ax
        0x8e, 0xc0,                         // mov es, ax
        0x31, 0xc0,                         // xor eax, eax
        0x8e, 0xe0,                         // mov fs, ax (null -> clears FS.base)
        0x8e, 0xe8,                         // mov gs, ax (null -> clears GS.base)
        0xfd,                               // std (DF=1)
        0x9c,                               // pushfq
        0x48, 0x81, 0x0c, 0x24, 0x00, 0x00, 0x04, 0x00, // or qword ptr [rsp], 0x40000 (AC=1)
        0x9d,                               // popfq
        0xb8, 0x27, 0x00, 0x00, 0x00,       // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                         // syscall
    ];

    /// Task B: store all 16 GPRs, RFLAGS, DS/ES/FS/GS selectors, and `fs:[0]`/`gs:[0]`
    /// into `[rdi + 0x00 .. 0xb8)` before modifying any register, then `syscall`.
    #[rustfmt::skip]
    pub const CODE_TASK_B_PROBE: [u8; 159] = [
        0x48, 0x89, 0x07,                   // mov [rdi+0x00], rax
        0x48, 0x89, 0x5f, 0x08,             // mov [rdi+0x08], rbx
        0x48, 0x89, 0x4f, 0x10,             // mov [rdi+0x10], rcx
        0x48, 0x89, 0x57, 0x18,             // mov [rdi+0x18], rdx
        0x48, 0x89, 0x77, 0x20,             // mov [rdi+0x20], rsi
        0x48, 0x89, 0x7f, 0x28,             // mov [rdi+0x28], rdi
        0x48, 0x89, 0x6f, 0x30,             // mov [rdi+0x30], rbp
        0x48, 0x89, 0x67, 0x38,             // mov [rdi+0x38], rsp
        0x4c, 0x89, 0x47, 0x40,             // mov [rdi+0x40], r8
        0x4c, 0x89, 0x4f, 0x48,             // mov [rdi+0x48], r9
        0x4c, 0x89, 0x57, 0x50,             // mov [rdi+0x50], r10
        0x4c, 0x89, 0x5f, 0x58,             // mov [rdi+0x58], r11
        0x4c, 0x89, 0x67, 0x60,             // mov [rdi+0x60], r12
        0x4c, 0x89, 0x6f, 0x68,             // mov [rdi+0x68], r13
        0x4c, 0x89, 0x77, 0x70,             // mov [rdi+0x70], r14
        0x4c, 0x89, 0x7f, 0x78,             // mov [rdi+0x78], r15
        0x9c,                               // pushfq
        0x58,                               // pop rax
        0x48, 0x89, 0x87, 0x80, 0x00, 0x00, 0x00, // mov [rdi+0x80], rax (RFLAGS)
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x48, 0x89, 0x87, 0x88, 0x00, 0x00, 0x00, // ds -> +0x88
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x48, 0x89, 0x87, 0x90, 0x00, 0x00, 0x00, // es -> +0x90
        0x31, 0xc0, 0x66, 0x8c, 0xe0, 0x48, 0x89, 0x87, 0x98, 0x00, 0x00, 0x00, // fs -> +0x98
        0x31, 0xc0, 0x66, 0x8c, 0xe8, 0x48, 0x89, 0x87, 0xa0, 0x00, 0x00, 0x00, // gs -> +0xa0
        0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, // mov rax, fs:[0]
        0x48, 0x89, 0x87, 0xa8, 0x00, 0x00, 0x00, // fs:[0] -> +0xa8
        0x65, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, // mov rax, gs:[0]
        0x48, 0x89, 0x87, 0xb0, 0x00, 0x00, 0x00, // gs:[0] -> +0xb0
        0xb8, 0x27, 0x00, 0x00, 0x00,       // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                         // syscall
    ];

    /// `paddq xmm0, xmm1; movdqa xmm2, xmm0; paddq xmm2, xmm1; mov eax, 39; syscall`
    pub const CODE_FP_ADD: [u8; 19] = [
        0x66, 0x0f, 0xd4, 0xc1, // paddq xmm0, xmm1
        0x66, 0x0f, 0x6f, 0xd0, // movdqa xmm2, xmm0
        0x66, 0x0f, 0xd4, 0xd1, // paddq xmm2, xmm1
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
    ];

    pub fn make_fp(base: u64, xmm0: [u64; 2], xmm1: [u64; 2], mxcsr: u32) -> FpState {
        let mut fp = FpState::default();
        for (i, slot) in fp.xmm_space.iter_mut().enumerate() {
            *slot = [
                base.wrapping_add((i as u64) * 3 + 1),
                base.wrapping_add((i as u64) * 5 + 2),
            ];
        }
        fp.xmm_space[0] = xmm0;
        fp.xmm_space[1] = xmm1;
        fp.mxcsr = mxcsr;
        fp
    }

    pub fn fp_from_image(buf: &[u8]) -> FpState {
        let fixed: &[u8; FpState::FXSAVE_SIZE] = buf[..FpState::FXSAVE_SIZE].try_into().unwrap();
        FpState::from_le_bytes(fixed)
    }

    pub fn join_within<T>(h: std::thread::JoinHandle<T>, secs: u64, label: &str) -> T {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !h.is_finished() {
            assert!(Instant::now() < deadline, "{label} timed out after {secs}s");
            std::thread::sleep(Duration::from_millis(2));
        }
        h.join().expect("thread panicked")
    }
}

#[test]
fn systrap_x86_64_reset_vcpu_unknown_destroyed_never_ran_and_reuse() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    assert_eq!(
        p.reset_vcpu(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu = p
        .new_vcpu(&VcpuConfig {
            id: VcpuId(201),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    p.reset_vcpu(vcpu).expect("reset never-ran vcpu");

    for (space, seed) in [(space_a, 1u64), (space_b, 2), (space_a, 3)] {
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        regs.rbx = 0x1111_0000 | seed;
        regs.r12 = 0x2222_0000 | seed;
        assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        assert_eq!(regs.rip, CODE_VA + CODE_GETPID.len() as u64);
        assert_eq!(regs.rbx, 0x1111_0000 | seed);
        assert_eq!(regs.r12, 0x2222_0000 | seed);
        p.reset_vcpu(vcpu).expect("reset after run");
    }

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    assert_eq!(
        p.reset_vcpu(vcpu),
        Err(PlatformError::InvalidArgument),
        "reset_vcpu must refuse destroyed id"
    );

    p.destroy_address_space(space_b).expect("destroy space_b");
    p.destroy_address_space(space_a).expect("destroy space_a");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_clears_latched_kick() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space = p.new_address_space().expect("space");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    map_backing(
        p,
        space,
        CODE_VA,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);

    // Control: without reset_vcpu, a latched kick returns Exit::Kicked.
    p.kick(vcpu).expect("control kick");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
    assert_eq!(regs.rip, CODE_VA);

    // Pre-run kick cleared by reset_vcpu.
    p.kick(vcpu).expect("pre-kick 1");
    p.reset_vcpu(vcpu).expect("reset clears kick 1");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Post-run kick cleared by reset_vcpu.
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    p.kick(vcpu).expect("pre-kick 2");
    p.reset_vcpu(vcpu).expect("reset clears kick 2");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Kick after reset still works.
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    p.kick(vcpu).expect("post-reset kick");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Kicked));

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space).expect("destroy space");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_nothing_crosses() {
    use systrap_reset_helpers::{
        CODE_TASK_A, CODE_TASK_B_PROBE, CODE_VA, OUT_VA, STACK_TOP, STACK_VA, TLS_FS_VA, TLS_GS_VA,
    };

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let page = PAGE_SIZE as usize;
    let reg_a = host.alloc_backing(5 * page).expect("reg_a");
    let reg_b = host.alloc_backing(5 * page).expect("reg_b");
    write_region_bytes(reg_a.base, 0, &CODE_TASK_A);
    write_region_bytes(reg_b.base, 0, &CODE_TASK_B_PROBE);

    let fs_a = 0xaaaa_1111_2222_3333u64;
    let gs_a = 0xaaaa_4444_5555_6666u64;
    let fs_b = 0xbbbb_7777_8888_9999u64;
    let gs_b = 0xbbbb_cafe_babe_1234u64;
    write_region_u64(reg_a.base, 3 * page, fs_a);
    write_region_u64(reg_a.base, 4 * page, gs_a);
    write_region_u64(reg_b.base, 3 * page, fs_b);
    write_region_u64(reg_b.base, 4 * page, gs_b);

    let rw = Prot::READ.union(Prot::WRITE);
    let rx = Prot::READ.union(Prot::EXEC);
    for (space, reg_id) in [(space_a, reg_a.id), (space_b, reg_b.id)] {
        map_backing(p, space, CODE_VA, reg_id, 0, PAGE_SIZE, rx).expect("map code");
        map_backing(p, space, STACK_VA, reg_id, PAGE_SIZE, PAGE_SIZE, rw).expect("map stack");
        map_backing(p, space, OUT_VA, reg_id, 2 * PAGE_SIZE, PAGE_SIZE, rw).expect("map out");
        map_backing(p, space, TLS_FS_VA, reg_id, 3 * PAGE_SIZE, PAGE_SIZE, rw).expect("map fs");
        map_backing(p, space, TLS_GS_VA, reg_id, 4 * PAGE_SIZE, PAGE_SIZE, rw).expect("map gs");
    }

    let make_b_regs = || {
        let mut r = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        r.rax = 0x0101_0101_0101_0101;
        r.rbx = 0x0202_0202_0202_0202;
        r.rcx = 0x0303_0303_0303_0303;
        r.rdx = 0x0404_0404_0404_0404;
        r.rsi = 0x0505_0505_0505_0505;
        r.rdi = OUT_VA;
        r.rbp = 0x0606_0606_0606_0606;
        r.r8 = 0x0808_0808_0808_0808;
        r.r9 = 0x0909_0909_0909_0909;
        r.r10 = 0x0a0a_0a0a_0a0a_0a0a;
        r.r11 = 0x0b0b_0b0b_0b0b_0b0b;
        r.r12 = 0x0c0c_0c0c_0c0c_0c0c;
        r.r13 = 0x0d0d_0d0d_0d0d_0d0d;
        r.r14 = 0x0e0e_0e0e_0e0e_0e0e;
        r.r15 = 0x0f0f_0f0f_0f0f_0f0f;
        r.fs_base = TLS_FS_VA;
        r.gs_base = TLS_GS_VA;
        r
    };

    // Baseline from a brand-new vCPU running Task B in space_b.
    let fresh = p.new_vcpu(&VcpuConfig::default()).expect("fresh");
    let mut fresh_regs = make_b_regs();
    assert_eq!(p.run(fresh, space_b, &mut fresh_regs), Ok(Exit::Syscall));
    let mut expected_words = [0u64; 23];
    for (i, slot) in expected_words.iter_mut().enumerate() {
        *slot = read_region_u64(reg_b.base, 2 * page + i * 8);
    }
    p.destroy_vcpu(fresh).expect("destroy fresh");

    // Task A runs on `vcpu` in space_a and dirties GPRs, DS/ES, FS/GS, DF, AC.
    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs_a = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    regs_a.rax = 0xaaaa_0000_0000_0001;
    regs_a.rbx = 0xaaaa_0000_0000_0002;
    regs_a.rcx = 0xaaaa_0000_0000_0003;
    regs_a.rdx = 0xaaaa_0000_0000_0004;
    regs_a.rsi = 0xaaaa_0000_0000_0005;
    regs_a.rdi = 0xaaaa_0000_0000_0006;
    regs_a.rbp = 0xaaaa_0000_0000_0007;
    regs_a.r8 = 0xaaaa_0000_0000_0008;
    regs_a.r9 = 0xaaaa_0000_0000_0009;
    regs_a.r10 = 0xaaaa_0000_0000_000a;
    regs_a.r11 = 0xaaaa_0000_0000_000b;
    regs_a.r12 = 0xaaaa_0000_0000_000c;
    regs_a.r13 = 0xaaaa_0000_0000_000d;
    regs_a.r14 = 0xaaaa_0000_0000_000e;
    regs_a.r15 = 0xaaaa_0000_0000_000f;
    regs_a.fs_base = TLS_FS_VA;
    regs_a.gs_base = TLS_GS_VA;
    regs_a.eflags |= eflags::CF | eflags::ZF | eflags::OF;
    assert_eq!(p.run(vcpu, space_a, &mut regs_a), Ok(Exit::Syscall));
    assert_ne!(regs_a.eflags & eflags::DF, 0, "Task A must have set DF");
    assert_ne!(regs_a.eflags & eflags::AC, 0, "Task A must have set AC");

    // Reset vCPU and run Task B in space_b.
    p.reset_vcpu(vcpu).expect("reset_vcpu");
    write_region_bytes(reg_b.base, 2 * page, &[0u8; 23 * 8]);
    let mut regs_b = make_b_regs();
    assert_eq!(p.run(vcpu, space_b, &mut regs_b), Ok(Exit::Syscall));

    let labels = [
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15", "rflags", "ds", "es", "fs", "gs", "fs:[0]", "gs:[0]",
    ];
    for (i, label) in labels.iter().enumerate() {
        let got = read_region_u64(reg_b.base, 2 * page + i * 8);
        assert_eq!(
            got, expected_words[i],
            "Task B observed stale {label}: got={got:#x} expected={:#x}",
            expected_words[i]
        );
    }
    assert_eq!(
        read_region_u64(reg_b.base, 2 * page + 16 * 8) & (eflags::DF | eflags::AC | eflags::TF),
        0
    );
    assert_eq!(read_region_u64(reg_b.base, 2 * page + 21 * 8), fs_b);
    assert_eq!(read_region_u64(reg_b.base, 2 * page + 22 * 8), gs_b);

    // Same-space #1693 stale-base check: Task A clears FS/GS in space_a, reset, Task B reads them.
    write_region_bytes(reg_a.base, 0, &CODE_TASK_A);
    let mut regs_a2 = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    regs_a2.fs_base = TLS_FS_VA;
    regs_a2.gs_base = TLS_GS_VA;
    assert_eq!(p.run(vcpu, space_a, &mut regs_a2), Ok(Exit::Syscall));
    p.reset_vcpu(vcpu).expect("reset_vcpu same-space");

    write_region_bytes(reg_a.base, 0, &CODE_TASK_B_PROBE);
    write_region_bytes(reg_a.base, 2 * page, &[0u8; 23 * 8]);
    let mut regs_b_same = make_b_regs();
    assert_eq!(p.run(vcpu, space_a, &mut regs_b_same), Ok(Exit::Syscall));
    assert_eq!(
        read_region_u64(reg_a.base, 2 * page + 21 * 8),
        fs_a,
        "same-space fs:[0]"
    );
    assert_eq!(
        read_region_u64(reg_a.base, 2 * page + 22 * 8),
        gs_a,
        "same-space gs:[0]"
    );

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space_b).expect("destroy space_b");
    p.destroy_address_space(space_a).expect("destroy space_a");
    drop(plat);
    host.release_region(reg_b.id).expect("release reg_b");
    host.release_region(reg_a.id).expect("release reg_a");
}

#[test]
fn systrap_x86_64_reset_vcpu_releases_thread_and_destroys_previous_space() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu1 = p.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let vcpu2 = p.new_vcpu(&VcpuConfig::default()).expect("vcpu2");

    // Run vcpu1 in space_a -> thread 0 is owned by vcpu1.
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu1, space_a, &mut regs), Ok(Exit::Syscall));
    let threads_before = plat.debug_vcpu_threads(space_a);
    assert_eq!(threads_before.len(), 1);

    // Reset vcpu1: releases thread 0 ownership so vcpu2 reuses thread 0 instead of spawning thread 1.
    p.reset_vcpu(vcpu1).expect("reset vcpu1");
    let mut regs2 = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu2, space_a, &mut regs2), Ok(Exit::Syscall));
    let threads_after = plat.debug_vcpu_threads(space_a);
    assert_eq!(
        threads_after, threads_before,
        "vcpu2 must reuse space_a's released thread 0 rather than spawning a second stub thread"
    );

    // Reset vcpu2, destroy space_a, then run vcpu1 cleanly in space_b.
    p.reset_vcpu(vcpu2).expect("reset vcpu2");
    p.destroy_address_space(space_a).expect("destroy space_a");

    let mut regs_b = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu1, space_b, &mut regs_b), Ok(Exit::Syscall));
    assert_eq!(regs_b.orig_rax, syscall::SYS_GETPID);

    p.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    p.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    p.destroy_address_space(space_b).expect("destroy space_b");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_fp_isolation_across_spaces() {
    use systrap_reset_helpers::{CODE_FP_ADD, CODE_VA, STACK_TOP, fp_from_image, make_fp};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_FP_ADD);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut out = [0u8; FP_BUF];

    // 1. Run in A with FP image X, leaving X' live in A's stub thread.
    let fp_x = make_fp(0xaaaa_0000, [100, 200], [300, 400], 0x1f80);
    p.set_fp_state(vcpu, &fx_image(p, &fp_x)).expect("set fp X");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    // 2. Reset, set Y, run in B then directly in A (no intervening get_fp_state).
    p.reset_vcpu(vcpu).expect("reset_vcpu 1");
    let fp_y = make_fp(0xbbbb_0000, [10, 20], [30, 40], 0x3f80);
    p.set_fp_state(vcpu, &fx_image(p, &fp_y)).expect("set fp Y");
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    p.get_fp_state(vcpu, &mut out).expect("get fp after B->A");
    let got = fp_from_image(&out);
    assert_eq!(got.xmm_space[0], [70, 100]);
    assert_eq!(got.xmm_space[2], [100, 140]);
    for i in [1usize].into_iter().chain(3..16) {
        assert_eq!(got.xmm_space[i], fp_y.xmm_space[i], "xmm{i} mismatch");
    }
    assert_eq!(got.mxcsr, fp_y.mxcsr);

    // 3. Reset, destroy A, then get_fp_state + set_fp_state + run in B must succeed.
    p.reset_vcpu(vcpu).expect("reset_vcpu 2");
    p.destroy_address_space(space_a).expect("destroy space_a");
    p.get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after destroy A");
    let fp_y2 = make_fp(0xcccc_0000, [1, 2], [3, 4], 0x1f80);
    p.set_fp_state(vcpu, &fx_image(p, &fp_y2))
        .expect("set fp Y2");
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    p.get_fp_state(vcpu, &mut out).expect("get fp after B");
    let got2 = fp_from_image(&out);
    assert_eq!(got2.xmm_space[0], [4, 6]);
    assert_eq!(got2.xmm_space[2], [7, 10]);
    assert_eq!(got2.xmm_space[15], fp_y2.xmm_space[15]);

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space_b).expect("destroy space_b");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_reuse_200_no_thread_or_fd_leak() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    const HELPER_ENV: &str = "RVISOR_SYSTRAP_RESET_LEAK_HELPER";
    const DEADLINE_SECS: u64 = 60;

    if std::env::var_os(HELPER_ENV).is_none() {
        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "reset_and_pool::systrap_x86_64_reset_vcpu_reuse_200_no_thread_or_fd_leak",
                "--test-threads=1",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated helper");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
        let status = loop {
            if let Some(st) = guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                guard.0 = None;
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "isolated leak-check helper timed out after {DEADLINE_SECS}s"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "isolated leak-check helper failed: {status}"
        );
        return;
    }

    let count_dir = |path: &str| -> usize {
        fs::read_dir(path)
            .expect("read_dir")
            .filter_map(Result::ok)
            .count()
    };

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    // Disable background stub pool refill thread fluctuation during the tight leak check.
    let cfg = SeccompTrapConfig {
        stub_pool_size: 0,
        ..Default::default()
    };
    let plat =
        SeccompTrapPlatform::with_registry_and_config(Arc::clone(&registry), cfg).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let init_fp = fx_image(p, &FpState::default());

    // Warm up past `DEFAULT_PATCH_THRESHOLD` per space so the lazy per-space
    // usertrap memfd is allocated before snapshotting `/proc/self/fd`.
    let warmup_per_space = usize::try_from(SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD)
        .expect("threshold fits usize")
        + 2;
    for _ in 0..warmup_per_space {
        for space in [space_a, space_b] {
            p.set_fp_state(vcpu, &init_fp).expect("warmup set_fp");
            let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
            assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            p.reset_vcpu(vcpu).expect("warmup reset");
        }
    }

    let tasks_before = count_dir("/proc/self/task");
    let fds_before = count_dir("/proc/self/fd");
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);

    for i in 0..200u64 {
        assert!(
            Instant::now() < deadline,
            "200-iter reuse loop exceeded {DEADLINE_SECS}s at iter {i}"
        );
        let space = if i % 2 == 0 { space_a } else { space_b };
        p.set_fp_state(vcpu, &init_fp).expect("set_fp");
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        regs.rbx = 0x7700 + i;
        assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        assert_eq!(regs.rbx, 0x7700 + i);
        p.reset_vcpu(vcpu).expect("reset_vcpu");
    }

    assert_eq!(plat.debug_vcpu_threads(space_a).len(), 1);
    assert_eq!(plat.debug_vcpu_threads(space_b).len(), 1);

    let tasks_after = count_dir("/proc/self/task");
    let fds_after = count_dir("/proc/self/fd");
    assert!(
        tasks_after <= tasks_before,
        "thread leak: before={tasks_before}, after={tasks_after}"
    );
    assert!(
        fds_after <= fds_before,
        "fd leak: before={fds_before}, after={fds_after}"
    );

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space_b).expect("destroy space_b");
    p.destroy_address_space(space_a).expect("destroy space_a");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_concurrent_shared_private_and_space_churn() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP, join_within};

    const WORKERS: usize = 4;
    const ROUNDS: u64 = 16;
    const DEADLINE_SECS: u64 = 60;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat"));

    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);

    let shared_space = plat.new_address_space().expect("shared_space");
    map_backing(
        plat.as_ref(),
        shared_space,
        CODE_VA,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map shared");

    let mut priv_spaces = Vec::with_capacity(WORKERS);
    let mut vcpus = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let s = plat.new_address_space().expect("priv_space");
        map_backing(
            plat.as_ref(),
            s,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map priv");
        priv_spaces.push(s);
        vcpus.push(plat.new_vcpu(&VcpuConfig::default()).expect("vcpu"));
    }

    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let done = Arc::new(AtomicBool::new(false));

    struct ChurnGuard {
        done: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<u64>>,
    }
    impl ChurnGuard {
        fn stop_and_join(mut self) -> u64 {
            self.done.store(true, Ordering::Release);
            let h = self.handle.take().expect("churn handle");
            join_within(h, DEADLINE_SECS, "space churn thread")
        }
    }
    impl Drop for ChurnGuard {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                if std::thread::panicking() {
                    let dl = Instant::now() + Duration::from_secs(DEADLINE_SECS);
                    while !h.is_finished() && Instant::now() < dl {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if h.is_finished() {
                        let _ = h.join();
                    }
                } else {
                    let _ = join_within(h, DEADLINE_SECS, "space churn thread");
                }
            }
        }
    }

    let churn_plat = Arc::clone(&plat);
    let churn_bar = Arc::clone(&barrier);
    let churn_done = Arc::clone(&done);
    let churn_guard = ChurnGuard {
        done: Arc::clone(&done),
        handle: Some(std::thread::spawn(move || {
            churn_bar.wait();
            let mut created = 0u64;
            loop {
                assert!(Instant::now() < deadline, "churn timed out after {created}");
                let s = churn_plat.new_address_space().expect("churn new space");
                churn_plat
                    .destroy_address_space(s)
                    .expect("churn destroy space");
                created += 1;
                if churn_done.load(Ordering::Acquire) {
                    break;
                }
            }
            created
        })),
    };

    let mut handles = Vec::with_capacity(WORKERS);
    for w in 0..WORKERS {
        let plat = Arc::clone(&plat);
        let bar = Arc::clone(&barrier);
        let vcpu = vcpus[w];
        let priv_space = priv_spaces[w];
        handles.push(std::thread::spawn(move || {
            bar.wait();
            for round in 0..ROUNDS {
                assert!(Instant::now() < deadline, "worker {w} timed out at {round}");
                let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                regs.rbx = ((w as u64) << 16) | round;
                assert_eq!(plat.run(vcpu, shared_space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
                assert_eq!(regs.rbx, ((w as u64) << 16) | round);
                plat.reset_vcpu(vcpu).expect("reset after shared");

                let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                regs.rbx = ((w as u64) << 16) | round | 0x8000;
                assert_eq!(plat.run(vcpu, priv_space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
                assert_eq!(regs.rbx, ((w as u64) << 16) | round | 0x8000);
                plat.reset_vcpu(vcpu).expect("reset after private");
            }
        }));
    }

    for (w, h) in handles.into_iter().enumerate() {
        join_within(h, DEADLINE_SECS, &format!("worker {w}"));
    }
    let churned = churn_guard.stop_and_join();
    assert!(churned > 0);

    for vcpu in vcpus {
        plat.destroy_vcpu(vcpu).expect("destroy vcpu");
    }
    for s in priv_spaces {
        plat.destroy_address_space(s).expect("destroy priv");
    }
    plat.destroy_address_space(shared_space)
        .expect("destroy shared");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}
