use crate::harness::*;

/// Syscall-site patching (`usertrap`): hot `mov $nr, %eax; syscall` sites become a jump
/// to stub code that skips `SIGSYS` + `rt_sigreturn`, invisibly to `Platform` callers.
mod ut {
    use crate::harness::*;
    use rvisor_kernel_core::HostRegion;

    pub const CODE_VA: u64 = 0x0100_0000;
    pub const STACK_VA: u64 = 0x0101_0000;
    pub const DATA_VA: u64 = 0x0102_0000;
    pub const THRESHOLD: u32 = SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD;

    /// `L: mov eax, 39; syscall; jmp L`
    pub const LOOP: u64 = 0x000;
    /// `mov eax, 102; jmp LOOP + 5` (into the old `syscall` of the patched site)
    pub const JUMP5: u64 = 0x040;
    /// `mov eax, 39; syscall; hlt`
    pub const SITE: u64 = 0x080;
    /// `pushfq; or qword [rsp], TF; popfq; mov eax, 39; syscall; hlt`
    pub const TF_POPF: u64 = 0x0c0;
    pub const TF_SITE: u64 = 0x0cb;
    /// `movq rbx, xmm0; mov eax, 15; syscall; hlt` (signal handler ending in rt_sigreturn)
    pub const HANDLER: u64 = 0x100;
    /// `L: wrgsbase rdi; mov eax, 39; syscall; jmp L`
    pub const WRGS: u64 = 0x140;
    /// `mov eax, 39; syscall; jmp $`
    pub const SPIN: u64 = 0x180;

    pub fn code_page() -> Vec<u8> {
        let mut c = vec![0xccu8; PAGE_SIZE as usize];
        let mut put =
            |off: u64, b: &[u8]| c[off as usize..off as usize + b.len()].copy_from_slice(b);
        put(LOOP, &[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf7]);
        let rel = (LOOP + 5).wrapping_sub(JUMP5 + 10) as u32;
        put(JUMP5, &[0xb8, 0x66, 0, 0, 0, 0xe9]);
        put(JUMP5 + 6, &rel.to_le_bytes());
        put(SITE, &[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xf4]);
        put(
            TF_POPF,
            &[0x9c, 0x48, 0x81, 0x0c, 0x24, 0x00, 0x01, 0x00, 0x00, 0x9d],
        );
        put(TF_SITE - 1, &[0x9d, 0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xf4]);
        put(
            HANDLER,
            &[
                0x66, 0x48, 0x0f, 0x7e, 0xc3, 0xb8, 0x0f, 0, 0, 0, 0x0f, 0x05, 0xf4,
            ],
        );
        put(
            WRGS,
            &[
                0xf3, 0x48, 0x0f, 0xae, 0xdf, 0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf2,
            ],
        );
        put(SPIN, &[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xfe]);
        c
    }

    pub struct Env {
        pub host: LinuxHost,
        pub plat: Arc<SeccompTrapPlatform>,
        pub space: SpaceId,
        pub code: HostRegion,
        pub data: HostRegion,
    }

    impl Env {
        pub fn new() -> Self {
            Self::with_config(SeccompTrapConfig::default().with_patch_threshold(THRESHOLD))
        }

        pub fn with_config(config: SeccompTrapConfig) -> Self {
            let registry = Arc::new(BackingRegistry::new());
            let host = LinuxHost::with_registry(Arc::clone(&registry));
            let plat = Arc::new(
                SeccompTrapPlatform::with_registry_and_config(registry, config).expect("platform"),
            );
            let space = plat.new_address_space().expect("space");
            let code = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            write_region_bytes(code.base, 0, &code_page());
            let data = host.alloc_backing(2 * PAGE_SIZE as usize).expect("data");
            let env = Self {
                host,
                plat,
                space,
                code,
                data,
            };
            env.map_code(env.code.id, Prot::READ.union(Prot::EXEC));
            map_backing(
                env.plat.as_ref(),
                space,
                STACK_VA,
                env.data.id,
                0,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map stack");
            map_backing(
                env.plat.as_ref(),
                space,
                DATA_VA,
                env.data.id,
                PAGE_SIZE,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map data");
            env
        }

        pub fn map_code(&self, region: RegionId, prot: Prot) {
            map_backing(
                self.plat.as_ref(),
                self.space,
                CODE_VA,
                region,
                0,
                PAGE_SIZE,
                prot,
            )
            .expect("map code");
        }

        pub fn vcpu(&self) -> VcpuId {
            self.plat.new_vcpu(&VcpuConfig::default()).expect("vcpu")
        }

        pub fn regs(&self, off: u64) -> rvisor_kernel_arch::Regs {
            X86_64::init_user_regs(CODE_VA + off, STACK_VA + PAGE_SIZE - 128)
        }

        pub fn stats(&self) -> rvisor_kernel_platform::systrap::x86_64::UsertrapStats {
            self.plat
                .debug_usertrap_stats(self.space)
                .expect("usertrap stats")
        }

        /// Run `vcpu` from `off` until it has trapped there `n` times (each run starts at `off`).
        pub fn hammer(&self, vcpu: VcpuId, off: u64, n: u32, nr: u64) {
            for _ in 0..n {
                let mut r = self.regs(off);
                assert_eq!(self.plat.run(vcpu, self.space, &mut r), Ok(Exit::Syscall));
                assert_eq!(r.orig_rax, nr);
            }
        }

        pub fn code_mapping(&self) -> String {
            let pid = self.plat.stub_pid(self.space).expect("pid");
            let maps = fs::read_to_string(format!("/proc/{pid}/maps")).expect("maps");
            let want = format!("{CODE_VA:08x}-");
            maps.lines()
                .find(|l| l.starts_with(&want))
                .unwrap_or_default()
                .to_owned()
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = self.plat.destroy_address_space(self.space);
            let _ = self.host.release_region(self.code.id);
            let _ = self.host.release_region(self.data.id);
        }
    }

    pub fn has_fsgsbase() -> bool {
        let env = Env::new();
        env.plat
            .debug_stub_layout(env.space)
            .is_some_and(|l| l.has_fsgsbase)
    }
}

/// A site that traps `THRESHOLD` times is patched; afterwards it never raises `SIGSYS`,
/// the stub runs it from a private copy of the page, and the backing bytes stay untouched.
#[test]
fn systrap_x86_64_ut_hot_site_is_patched_and_stops_trapping() {
    if !ut::has_fsgsbase() {
        eprintln!("skipping: no FSGSBASE, patching is off");
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let original = ut::code_page();
    assert!(!env.code_mapping().contains("rvisor-usertrap"));

    let mut r = env.regs(ut::LOOP);
    for i in 0..(ut::THRESHOLD as u64 + 1000) {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.rip, ut::CODE_VA + 7);
        r.rax = i;
    }
    let st = env.stats();
    assert_eq!(st.patched_sites, 1);
    assert_eq!(
        st.sigsys_exits,
        ut::THRESHOLD as u64,
        "zero SIGSYS once patched"
    );
    assert_eq!(st.patched_exits, 1000);
    assert!(
        env.code_mapping().contains("rvisor-usertrap"),
        "patched text must be a stub-private copy: {}",
        env.code_mapping()
    );
    let mut now = vec![0u8; PAGE_SIZE as usize];
    // SAFETY: `code` is a live host backing of one page.
    unsafe {
        core::ptr::copy_nonoverlapping(env.code.base as *const u8, now.as_mut_ptr(), now.len());
    }
    assert!(now == original, "backing memfd bytes must stay unpatched");
}

/// A guest jump to `site + 5` (the old `syscall`) hits `0x06` (`#UD`) and still runs the
/// syscall in `rax`, with the registers a trapped syscall at `site + 5` would have.
#[test]
fn systrap_x86_64_ut_jump_into_patched_site_runs_the_syscall() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 1);
    for _ in 0..3 {
        let mut r = env.regs(ut::JUMP5);
        r.eflags |= eflags::CF | eflags::ZF;
        r.rbx = 0x1234;
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETUID);
        assert_eq!(r.rax, syscall::SYS_GETUID);
        assert_eq!(r.rip, ut::CODE_VA + 7);
        assert_eq!(r.rcx, ut::CODE_VA + 7);
        assert_eq!(r.r11, r.eflags);
        assert_eq!(
            r.eflags & (eflags::CF | eflags::ZF),
            eflags::CF | eflags::ZF
        );
        assert_eq!(r.rbx, 0x1234);
    }
    assert_eq!(env.stats().ud_exits, 3);
}

/// Every register a `Platform` caller sees after a patched syscall equals what the
/// trapped syscall reported for the same entry state, FP state included.
#[test]
fn systrap_x86_64_ut_patched_registers_equal_trapped_registers() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let mut fp = FpState::default_user();
    for (i, x) in fp.xmm_space.iter_mut().enumerate() {
        *x = [0x0101_0101_0101_0101 * (i as u64 + 1), !(i as u64)];
    }
    fp.mxcsr = 0x1f80 | 0x6000;
    let mut start = env.regs(ut::SITE);
    for (i, reg) in [
        &mut start.rbx,
        &mut start.rcx,
        &mut start.rdx,
        &mut start.rsi,
        &mut start.rdi,
        &mut start.rbp,
        &mut start.r8,
        &mut start.r9,
        &mut start.r10,
        &mut start.r11,
        &mut start.r12,
        &mut start.r13,
        &mut start.r14,
        &mut start.r15,
    ]
    .into_iter()
    .enumerate()
    {
        *reg = 0x1111_0000_0000_0000 * (i as u64 + 1) + 0x77;
    }
    start.rax = 0xdead_beef;
    start.fs_base = ut::DATA_VA + 0x100;
    start.eflags |= eflags::CF
        | eflags::PF
        | eflags::AF
        | eflags::ZF
        | eflags::SF
        | eflags::DF
        | eflags::OF
        | eflags::AC;

    let mut exits = Vec::new();
    let mut fps = Vec::new();
    for _ in 0..(ut::THRESHOLD + 3) {
        env.plat
            .set_fp_state(vcpu, &fx_image(&*env.plat, &fp))
            .expect("set_fp_state");
        let mut r = start;
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        let mut out = vec![0u8; FP_BUF];
        env.plat.get_fp_state(vcpu, &mut out).expect("get_fp_state");
        exits.push(r);
        fps.push(out);
    }
    let st = env.stats();
    assert_eq!(st.sigsys_exits, ut::THRESHOLD as u64);
    assert_eq!(st.patched_exits, 3);
    let trapped = exits[0];
    assert_eq!(trapped.rcx, ut::CODE_VA + ut::SITE + 7);
    assert_eq!(trapped.r11, trapped.eflags);
    for (patched, pfp) in exits[ut::THRESHOLD as usize..]
        .iter()
        .zip(&fps[ut::THRESHOLD as usize..])
    {
        assert_eq!(*patched, trapped, "patched exit registers");
        assert!(*pfp == fps[0], "patched exit FP state");
    }
    assert_eq!(
        FpState::from_le_bytes(fps[0][..FpState::FXSAVE_SIZE].try_into().unwrap()).xmm_space,
        fp.xmm_space
    );
}

/// The patched path's `CMD_SET_FP` clamps MXCSR in the stub with the hardware mask from the
/// read-only page, as the frame path does with the frame's mask: FP bytes in shared memory
/// are not trusted to be loadable.
#[test]
fn systrap_x86_64_ut_patched_set_fp_clamps_mxcsr_in_the_stub() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let mut fp = FpState::default_user();
    fp.mxcsr = 0x1f80 | 0x6000;
    let mxcsr_after_call = || {
        env.plat
            .set_fp_state(vcpu, &fx_image(&*env.plat, &fp))
            .expect("set_fp_state");
        let mut r = env.regs(ut::SITE);
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        let mut out = vec![0u8; FP_BUF];
        env.plat.get_fp_state(vcpu, &mut out).expect("get_fp_state");
        FpState::from_le_bytes(out[..FpState::FXSAVE_SIZE].try_into().unwrap()).mxcsr
    };
    // The first patched exit still loaded its FP state through a signal frame; the one
    // after it loads from the thread parked on the patched path.
    for _ in 0..(ut::THRESHOLD + 2) {
        assert_eq!(mxcsr_after_call(), 0x7f80);
    }
    env.plat.debug_set_stub_mxcsr_mask(env.space, 0x1f80);
    assert_eq!(mxcsr_after_call(), 0x1f80, "stub-side clamp");
    let st = env.stats();
    assert_eq!(st.sigsys_exits, ut::THRESHOLD as u64);
    assert_eq!(st.patched_exits, 3);
}

/// Two vCPUs hammer one site concurrently, across the moment it is patched.
#[test]
fn systrap_x86_64_ut_two_vcpus_hammer_one_site_while_it_is_patched() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = Arc::new(ut::Env::new());
    let bar = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2u64)
        .map(|w| {
            let env = Arc::clone(&env);
            let bar = Arc::clone(&bar);
            std::thread::spawn(move || {
                let vcpu = env.vcpu();
                let mut r = env.regs(ut::LOOP);
                r.r12 = 0xabc0 + w;
                bar.wait();
                for i in 0..5_000u64 {
                    assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
                    assert_eq!(r.orig_rax, syscall::SYS_GETPID);
                    assert_eq!(r.rip, ut::CODE_VA + 7);
                    assert_eq!(r.r12, 0xabc0 + w);
                    r.rax = i;
                }
                env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
            })
        })
        .collect();
    for w in workers {
        w.join().expect("worker");
    }
    let st = env.stats();
    assert_eq!(st.patched_sites, 1);
    assert_eq!(st.sigsys_exits + st.patched_exits + st.ud_exits, 10_000);
    assert!(st.patched_exits > 9_000, "{st:?}");
}

/// `protect` (writable or not), `unmap` and `map` over a patched page drop its patches:
/// the guest then sees its backing again, including bytes written to the backing later.
#[test]
fn systrap_x86_64_ut_protect_unmap_and_remap_drop_patches() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let code_range = GuestRange::new(ut::CODE_VA, PAGE_SIZE);
    let rx = Prot::READ.union(Prot::EXEC);
    let patch = |nr: u64| {
        env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, nr);
        assert_eq!(env.stats().patched_sites, 1);
        assert!(env.code_mapping().contains("rvisor-usertrap"));
    };

    // Writable: the page goes back to its backing and later backing writes are seen.
    patch(syscall::SYS_GETPID);
    env.plat
        .protect(env.space, code_range, rx.union(Prot::WRITE))
        .expect("protect rwx");
    assert_eq!(env.stats().patched_sites, 0);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD * 2, syscall::SYS_GETPID);
    assert_eq!(
        env.stats().patched_sites,
        0,
        "a writable page is never patched"
    );
    write_region_bytes(env.code.base, 1, &[0x66]); // mov eax, 102
    env.plat
        .protect(env.space, code_range, rx)
        .expect("protect rx");
    env.hammer(vcpu, ut::LOOP, 1, syscall::SYS_GETUID);
    patch(syscall::SYS_GETUID);

    // Read-only and back: patches dropped, the site patches again once hot.
    env.plat
        .protect(env.space, code_range, Prot::READ)
        .expect("protect r");
    assert_eq!(env.stats().patched_sites, 0);
    let mut r = env.regs(ut::LOOP);
    assert_eq!(
        env.plat.run(vcpu, env.space, &mut r),
        Ok(Exit::Fault {
            addr: ut::CODE_VA,
            access: Access::EXEC
        })
    );
    env.plat
        .protect(env.space, code_range, rx)
        .expect("protect rx");
    patch(syscall::SYS_GETUID);

    // Unmap: the guest faults, nothing stays patched.
    env.plat.unmap(env.space, code_range).expect("unmap");
    assert_eq!(env.stats().patched_sites, 0);
    let mut r = env.regs(ut::LOOP);
    assert!(matches!(
        env.plat.run(vcpu, env.space, &mut r),
        Ok(Exit::Fault { addr, .. }) if addr == ut::CODE_VA
    ));

    // Remap another backing, patch it, then map the first one over it.
    let other = env.host.alloc_backing(PAGE_SIZE as usize).expect("other");
    let mut page = ut::code_page();
    page[1] = 110; // getppid
    write_region_bytes(other.base, 0, &page);
    env.map_code(other.id, rx);
    patch(110);
    env.map_code(env.code.id, rx);
    assert_eq!(env.stats().patched_sites, 0);
    env.hammer(vcpu, ut::LOOP, 1, syscall::SYS_GETUID);
    let mut now = vec![0u8; PAGE_SIZE as usize];
    // SAFETY: `other` is a live host backing of one page.
    unsafe { core::ptr::copy_nonoverlapping(other.base as *const u8, now.as_mut_ptr(), now.len()) };
    assert!(now == page, "backing bytes stay unpatched");
    env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    env.plat
        .unmap(env.space, code_range)
        .expect("unmap before release");
    env.host.release_region(other.id).expect("release other");
}

/// A writable mapping of the same backing page, in this space or another, drops the
/// patched copy, so the executable view stays coherent with writes through the alias.
#[test]
fn systrap_x86_64_ut_writable_alias_drops_patches() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 1);

    let other = env.plat.new_address_space().expect("second space");
    let alias_va = 0x0200_0000u64;
    map_backing(
        env.plat.as_ref(),
        other,
        alias_va,
        env.code.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("writable alias in another space");
    assert_eq!(env.stats().patched_sites, 0);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD * 2, syscall::SYS_GETPID);
    assert_eq!(
        env.stats().patched_sites,
        0,
        "a page with a writable alias is never patched"
    );
    env.plat
        .destroy_address_space(other)
        .expect("destroy second space");
    env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
}

/// A guest whose `%gs` base is its own (set through `run` or with `wrgsbase`) keeps
/// working through the trap path at patched sites, and its `gs_base` is preserved.
#[test]
fn systrap_x86_64_ut_foreign_gs_base_falls_back_to_trapping() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    let before = env.stats();

    // gs_base handed to `run` (as arch_prctl(ARCH_SET_GS) would).
    let mut r = env.regs(ut::LOOP);
    r.gs_base = ut::DATA_VA;
    r.eflags |= eflags::OF | eflags::SF;
    for i in 0..50 {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.rip, ut::CODE_VA + 7);
        assert_eq!(r.rcx, ut::CODE_VA + 7);
        assert_eq!(r.r11, r.eflags);
        assert_eq!(
            r.eflags & (eflags::OF | eflags::SF),
            eflags::OF | eflags::SF
        );
        assert_eq!(r.gs_base, ut::DATA_VA);
        r.rax = i;
    }
    let st = env.stats();
    assert_eq!(st.ud_exits - before.ud_exits, 50);
    assert_eq!(st.patched_exits, before.patched_exits);

    // gs_base set behind the warden's back with `wrgsbase`.
    let mut r = env.regs(ut::WRGS);
    r.rdi = ut::DATA_VA + 0x800;
    for _ in 0..(ut::THRESHOLD + 50) {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.gs_base, ut::DATA_VA + 0x800);
    }
    assert_eq!(env.stats().patched_sites, 2);

    // Back to gs_base 0: the fast path again.
    let before = env.stats();
    let mut r = env.regs(ut::LOOP);
    for _ in 0..20 {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.gs_base, 0);
    }
    assert_eq!(env.stats().patched_exits - before.patched_exits, 20);
}

/// The warden delivers signals at patched syscalls (new rip/rsp, FP state swapped) and the
/// handler returns with a patched `rt_sigreturn`; every register and FP value survives.
#[test]
fn systrap_x86_64_ut_signals_and_rt_sigreturn_during_patched_calls() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let mut base_fp = FpState::default_user();
    base_fp.xmm_space[0][0] = 0x0bad_cafe;
    env.plat
        .set_fp_state(vcpu, &fx_image(&*env.plat, &base_fp))
        .expect("set_fp_state");
    let mut r = env.regs(ut::LOOP);
    r.r13 = 0x1313;
    for i in 0..600u64 {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.r13, 0x1313);
        r.rax = i;
        if i % 3 != 0 {
            continue;
        }
        // Deliver a signal: save context, enter the handler with marker FP state.
        let saved = r;
        let mut saved_fp = vec![0u8; FP_BUF];
        env.plat
            .get_fp_state(vcpu, &mut saved_fp)
            .expect("get_fp_state");
        assert_eq!(
            FpState::from_le_bytes(saved_fp[..FpState::FXSAVE_SIZE].try_into().unwrap()).xmm_space
                [0],
            base_fp.xmm_space[0]
        );
        let mut fp = base_fp;
        fp.xmm_space[0][0] = 0x5100 + i;
        env.plat
            .set_fp_state(vcpu, &fx_image(&*env.plat, &fp))
            .expect("set handler fp");
        r.rip = ut::CODE_VA + ut::HANDLER;
        r.rsp -= 512;
        r.rdi = 10;
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_RT_SIGRETURN);
        assert_eq!(r.rbx, 0x5100 + i, "handler saw the signal FP state");
        // rt_sigreturn: restore the interrupted context.
        r = saved;
        env.plat.set_fp_state(vcpu, &saved_fp).expect("restore fp");
    }
    assert_eq!(
        env.stats().patched_sites,
        2,
        "both the loop and rt_sigreturn sites"
    );
    let mut out = vec![0u8; FP_BUF];
    env.plat.get_fp_state(vcpu, &mut out).expect("get_fp_state");
    assert_eq!(
        FpState::from_le_bytes(out[..FpState::FXSAVE_SIZE].try_into().unwrap()).xmm_space[0],
        base_fp.xmm_space[0]
    );
}

/// Single-stepping reaches a patched site: `TF` from `popf` reports `SIGTRAP` at the site
/// (never inside the stub), and stepping on runs the syscall.
#[test]
fn systrap_x86_64_ut_single_step_onto_patched_site() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::TF_SITE, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 1);
    let mut r = env.regs(ut::TF_POPF);
    match env.plat.run(vcpu, env.space, &mut r) {
        Ok(Exit::Signal(info)) => assert_eq!(info.signo, SIGTRAP),
        other => panic!("expected SIGTRAP, got {other:?}"),
    }
    assert_eq!(r.rip, ut::CODE_VA + ut::TF_SITE);
    r.eflags |= eflags::TF; // still stepping, as a tracer would resume it
    assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
    assert_eq!(r.orig_rax, syscall::SYS_GETPID);
    assert_eq!(r.rip, ut::CODE_VA + ut::TF_SITE + 7);
}

/// Kicks at random moments around patched syscalls (before `run`, during the patched
/// handshake, while the guest spins after it) always end the run with `Exit::Kicked`.
#[test]
fn systrap_x86_64_ut_kick_during_patched_calls_is_never_lost() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = Arc::new(ut::Env::new());
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::SPIN, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    let (go_tx, go_rx) = std::sync::mpsc::channel::<u64>();
    let kicker = {
        let env = Arc::clone(&env);
        std::thread::spawn(move || {
            while let Ok(delay_ns) = go_rx.recv() {
                let t = Instant::now();
                while t.elapsed() < Duration::from_nanos(delay_ns) {
                    core::hint::spin_loop();
                }
                env.plat.kick(vcpu).expect("kick");
            }
        })
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let driver = {
        let env = Arc::clone(&env);
        std::thread::spawn(move || {
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            let mut kicked = 0;
            for _ in 0..1_500 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let mut r = env.regs(ut::SPIN);
                go_tx.send(seed % 40_000).expect("go");
                // The kick lands before, during or after the patched syscall; either way
                // the run that spins afterwards must end.
                loop {
                    match env.plat.run(vcpu, env.space, &mut r) {
                        Ok(Exit::Syscall) => assert_eq!(r.orig_rax, syscall::SYS_GETPID),
                        Ok(Exit::Kicked) => break,
                        other => panic!("unexpected exit {other:?}"),
                    }
                }
                kicked += 1;
            }
            done_tx.send(kicked).expect("done");
        })
    };
    let kicked = done_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("a kick was lost: run never returned");
    assert_eq!(kicked, 1_500);
    driver.join().expect("driver");
    kicker.join().expect("kicker");
    assert_eq!(env.stats().patched_sites, 1);
    assert!(env.stats().patched_exits > 0);
}

/// With patching off (or `RVISOR_SYSTRAP_PATCH=0` in the default config) nothing is patched.
#[test]
fn systrap_x86_64_ut_patching_off_never_patches() {
    let env = ut::Env::with_config(SeccompTrapConfig::default().with_patch_threshold(0));
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, 200, syscall::SYS_GETPID);
    let st = env.stats();
    assert_eq!(st.patched_sites, 0);
    assert_eq!(st.sigsys_exits, 200);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
}

/// A private-file page can hold the guest's CoW writes, which a copy made from the file
/// would undo: such pages are never patched, and the guest keeps seeing its own bytes.
#[test]
fn systrap_x86_64_ut_private_file_pages_are_never_patched() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let tmp = temp_dir("ut-private");
    let path = tmp.path().join("text.bin");
    fs::write(&path, ut::code_page()).expect("write text.bin");
    let src = env
        .host
        .register_readonly_file(File::open(&path).expect("open text.bin"))
        .expect("register text.bin");
    let file = env
        .host
        .map_readonly_private(src, 0, PAGE_SIZE as usize)
        .expect("map text.bin");
    env.map_code(file.id, Prot::READ.union(Prot::EXEC));
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD * 4, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 0);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
    env.plat
        .unmap(env.space, GuestRange::new(ut::CODE_VA, PAGE_SIZE))
        .expect("unmap");
    env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    env.host.release_region(file.id).expect("release file");
    env.host.unregister_source(src).expect("unregister");
}
