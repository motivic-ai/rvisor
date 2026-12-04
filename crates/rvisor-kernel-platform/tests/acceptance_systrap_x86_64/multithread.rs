use crate::harness::*;

mod mt {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
    use rvisor_kernel_core::{
        Access, Exit, GuestRange, Host, Platform, PlatformError, Prot, RegionId, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::LinuxHost;

    use crate::harness::{map_backing, read_region_u64, write_region_bytes, write_region_u64};

    pub const CODE_VA: u64 = 0x00d0_0000;
    pub const DATA_VA: u64 = 0x00d1_0000;
    pub const PROBE_VA: u64 = 0x00d2_0000;
    pub const EXTRA_VA: u64 = 0x00d3_0000;
    const STACK_TOP: u64 = 0x00d4_0000;
    const RETURN_TIMEOUT: Duration = Duration::from_secs(10);

    /// `mov qword [rdi], 1; .w: pause; cmp qword [rdi], 2; jne .w; mov eax, 39; syscall`
    pub const HANDSHAKE_A: u64 = 0x000;
    /// `.w: pause; cmp qword [rdi], 1; jne .w; mov qword [rdi], 2; mov eax, 39; syscall`
    pub const HANDSHAKE_B: u64 = 0x040;
    /// `.l: inc qword [rdi]; jmp .l`
    pub const SPIN_COUNT: u64 = 0x080;
    /// `.l: mov rax, [rsi]; inc qword [rdi]; jmp .l`
    pub const READ_PROBE: u64 = 0x0c0;
    /// `.l: mov [rsi], rax; inc qword [rdi]; jmp .l`
    pub const WRITE_PROBE: u64 = 0x100;
    /// `mov eax, 39; syscall`
    pub const GETPID: u64 = 0x180;
    /// `mov rbx, [rdi]; mov eax, 39; syscall`
    pub const READ_ONE: u64 = 0x1c0;
    /// Forges MM completions: `.l: mov eax, [rdi]; mov rdx, [rdi + 0x18];
    /// mov [rsi + 0x50], rdx; mov [rsi + 0x40], eax; jmp .l` with rdi = RO MM page and
    /// rsi = process-wide page (ack hint at +0x40, result at +0x50).
    pub const FORGER: u64 = 0x200;

    #[rustfmt::skip]
    const CODE: &[(u64, &[u8])] = &[
        (HANDSHAKE_A, &[
            0x48, 0xc7, 0x07, 0x01, 0x00, 0x00, 0x00,
            0xf3, 0x90,
            0x48, 0x83, 0x3f, 0x02,
            0x75, 0xf8,
            0xb8, 0x27, 0x00, 0x00, 0x00,
            0x0f, 0x05,
        ]),
        (HANDSHAKE_B, &[
            0xf3, 0x90,
            0x48, 0x83, 0x3f, 0x01,
            0x75, 0xf8,
            0x48, 0xc7, 0x07, 0x02, 0x00, 0x00, 0x00,
            0xb8, 0x27, 0x00, 0x00, 0x00,
            0x0f, 0x05,
        ]),
        (SPIN_COUNT, &[0x48, 0xff, 0x07, 0xeb, 0xfb]),
        (READ_PROBE, &[0x48, 0x8b, 0x06, 0x48, 0xff, 0x07, 0xeb, 0xf8]),
        (WRITE_PROBE, &[0x48, 0x89, 0x06, 0x48, 0xff, 0x07, 0xeb, 0xf8]),
        (GETPID, &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]),
        (READ_ONE, &[0x48, 0x8b, 0x1f, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]),
        (FORGER, &[
            0x8b, 0x07,
            0x48, 0x8b, 0x57, 0x18,
            0x48, 0x89, 0x56, 0x50,
            0x89, 0x46, 0x40,
            0xeb, 0xf1,
        ]),
    ];

    /// One space with code at `CODE_VA` (RX), data at `DATA_VA` (RW), a probe page at
    /// `PROBE_VA` (RW) and a spare page for MM ops (backing page 3, unmapped).
    pub struct Env<P: Platform + 'static> {
        pub plat: Arc<P>,
        pub host: LinuxHost,
        pub space: SpaceId,
        pub base: usize,
        pub region: RegionId,
        destroyed: bool,
    }

    impl<P: Platform + 'static> Env<P> {
        pub fn new(plat: Arc<P>) -> Self {
            let host = LinuxHost::new();
            let mem = host
                .alloc_backing(4 * PAGE_SIZE as usize)
                .expect("alloc_backing");
            for &(off, bytes) in CODE {
                write_region_bytes(mem.base, off as usize, bytes);
            }
            let space = plat.new_address_space().expect("new_address_space");
            let rw = Prot::READ.union(Prot::WRITE);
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
            map_backing(
                plat.as_ref(),
                space,
                DATA_VA,
                mem.id,
                PAGE_SIZE,
                PAGE_SIZE,
                rw,
            )
            .expect("map data");
            map_backing(
                plat.as_ref(),
                space,
                PROBE_VA,
                mem.id,
                2 * PAGE_SIZE,
                PAGE_SIZE,
                rw,
            )
            .expect("map probe");
            Self {
                plat,
                host,
                space,
                base: mem.base,
                region: mem.id,
                destroyed: false,
            }
        }

        pub fn data(&self, off: u64) -> u64 {
            read_region_u64(self.base, (PAGE_SIZE + off) as usize)
        }

        pub fn set_data(&self, off: u64, val: u64) {
            write_region_u64(self.base, (PAGE_SIZE + off) as usize, val);
        }

        pub fn regs(&self, entry: u64) -> Regs {
            X86_64::init_user_regs(CODE_VA + entry, STACK_TOP)
        }

        /// Start a vCPU on a fresh OS thread running `regs` once.
        pub fn start(&self, regs: Regs) -> Running {
            let (id_tx, id_rx) = mpsc::channel();
            let (tx, rx) = mpsc::channel();
            let plat = Arc::clone(&self.plat);
            let space = self.space;
            std::thread::spawn(move || {
                let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
                id_tx.send(vcpu).expect("send vcpu id");
                let mut r = regs;
                let res = plat.run(vcpu, space, &mut r);
                let _ = plat.destroy_vcpu(vcpu);
                let _ = tx.send((res, r));
            });
            Running {
                vcpu: id_rx.recv().expect("vcpu id"),
                rx,
            }
        }

        /// Wait until data counter `off` advances, proving its vCPU executes guest code.
        pub fn wait_advancing(&self, off: u64) {
            let start = self.data(off);
            let t0 = Instant::now();
            while self.data(off) == start {
                assert!(
                    t0.elapsed() < RETURN_TIMEOUT,
                    "counter +{off:#x} never advanced"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        pub fn destroy_space(&mut self) -> Result<(), PlatformError> {
            self.destroyed = true;
            self.plat.destroy_address_space(self.space)
        }
    }

    impl<P: Platform + 'static> Drop for Env<P> {
        fn drop(&mut self) {
            if !self.destroyed {
                let _ = self.plat.destroy_address_space(self.space);
            }
            let _ = self.host.release_region(self.region);
        }
    }

    pub struct Running {
        pub vcpu: VcpuId,
        rx: mpsc::Receiver<(Result<Exit, PlatformError>, Regs)>,
    }

    impl Running {
        pub fn wait(&self) -> (Result<Exit, PlatformError>, Regs) {
            self.rx
                .recv_timeout(RETURN_TIMEOUT)
                .expect("vCPU run did not return in time")
        }

        pub fn still_running(&self) -> bool {
            matches!(self.rx.try_recv(), Err(mpsc::TryRecvError::Empty))
        }

        pub fn kick_and_wait<P: Platform>(&self, plat: &P) -> Result<Exit, PlatformError> {
            plat.kick(self.vcpu).expect("kick");
            self.wait().0
        }
    }

    pub fn concurrent_handshake<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        for round in 0..20 {
            env.set_data(0, 0);
            let mut ra = env.regs(HANDSHAKE_A);
            let mut rb = env.regs(HANDSHAKE_B);
            ra.rdi = DATA_VA;
            rb.rdi = DATA_VA;
            let b = env.start(rb);
            let a = env.start(ra);
            let (exit_a, _) = a.wait();
            let (exit_b, _) = b.wait();
            assert_eq!(exit_a, Ok(Exit::Syscall), "round {round}: vCPU A");
            assert_eq!(exit_b, Ok(Exit::Syscall), "round {round}: vCPU B");
            assert_eq!(
                env.data(0),
                2,
                "round {round}: both vCPUs ran guest code at once"
            );
        }
    }

    pub fn mm_ops_while_vcpu_spins<P: Platform + 'static>(plat: Arc<P>, bound: Duration) {
        let env = Env::new(plat);
        let mut r = env.regs(SPIN_COUNT);
        r.rdi = DATA_VA + 0x80;
        let spinner = env.start(r);
        env.wait_advancing(0x80);
        let range = GuestRange::new(EXTRA_VA, PAGE_SIZE);
        let mut worst = Duration::ZERO;
        for _ in 0..50 {
            let t0 = Instant::now();
            map_backing(
                env.plat.as_ref(),
                env.space,
                EXTRA_VA,
                env.region,
                3 * PAGE_SIZE,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map while spinning");
            env.plat
                .protect(env.space, range, Prot::READ)
                .expect("protect while spinning");
            env.plat
                .unmap(env.space, range)
                .expect("unmap while spinning");
            worst = worst.max(t0.elapsed());
        }
        assert!(
            spinner.still_running(),
            "spinner must not have been stopped by MM ops"
        );
        env.wait_advancing(0x80);
        assert!(
            worst < bound,
            "map+protect+unmap took {worst:?} while a vCPU spun"
        );
        assert_eq!(spinner.kick_and_wait(env.plat.as_ref()), Ok(Exit::Kicked));
    }

    /// Start `entry` with rsi = `PROBE_VA` and a counter at data `+off`, wait until it runs,
    /// apply `revoke`, and require a fault on the probe page with at most one more access.
    pub fn revoke_running<P: Platform + 'static>(
        env: &Env<P>,
        entry: u64,
        off: u64,
        access: Access,
        revoke: impl FnOnce(),
    ) {
        let mut r = env.regs(entry);
        r.rdi = DATA_VA + off;
        r.rsi = PROBE_VA;
        let probe = env.start(r);
        env.wait_advancing(off);
        revoke();
        let after = env.data(off);
        let (exit, _) = probe.wait();
        let expected = if env.plat.caps().precise_fault_access {
            access
        } else {
            Access::UNKNOWN
        };
        assert_eq!(
            exit,
            Ok(Exit::Fault {
                addr: PROBE_VA,
                access: expected
            })
        );
        assert!(
            env.data(off) <= after + 1,
            "vCPU kept accessing the old mapping after the revoke returned"
        );
    }

    pub fn protect_unmap_revoke_running_vcpu<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        let probe = GuestRange::new(PROBE_VA, PAGE_SIZE);
        let rw = Prot::READ.union(Prot::WRITE);
        let remap = || {
            map_backing(
                env.plat.as_ref(),
                env.space,
                PROBE_VA,
                env.region,
                2 * PAGE_SIZE,
                PAGE_SIZE,
                rw,
            )
            .expect("remap probe")
        };
        revoke_running(&env, READ_PROBE, 0x100, Access::READ, || {
            env.plat
                .protect(env.space, probe, Prot::NONE)
                .expect("protect NONE")
        });
        env.plat
            .protect(env.space, probe, rw)
            .expect("restore probe");
        revoke_running(&env, WRITE_PROBE, 0x108, Access::WRITE, || {
            env.plat
                .protect(env.space, probe, Prot::READ)
                .expect("protect READ")
        });
        env.plat
            .protect(env.space, probe, rw)
            .expect("restore probe");
        revoke_running(&env, READ_PROBE, 0x110, Access::READ, || {
            env.plat.unmap(env.space, probe).expect("unmap")
        });
        remap();
        revoke_running(&env, WRITE_PROBE, 0x118, Access::WRITE, || {
            env.plat.unmap(env.space, probe).expect("unmap")
        });
    }

    pub fn kick_targets_only_its_vcpu<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        for round in 0..3 {
            let mut ra = env.regs(SPIN_COUNT);
            let mut rb = env.regs(SPIN_COUNT);
            ra.rdi = DATA_VA + 0x140;
            rb.rdi = DATA_VA + 0x148;
            let a = env.start(ra);
            let b = env.start(rb);
            env.wait_advancing(0x140);
            env.wait_advancing(0x148);
            assert_eq!(
                a.kick_and_wait(env.plat.as_ref()),
                Ok(Exit::Kicked),
                "round {round}"
            );
            assert!(b.still_running(), "round {round}: kick(A) must not stop B");
            env.wait_advancing(0x148);
            assert_eq!(
                b.kick_and_wait(env.plat.as_ref()),
                Ok(Exit::Kicked),
                "round {round}"
            );
        }
    }

    pub fn destroy_vcpu_while_another_runs<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        let mut ra = env.regs(SPIN_COUNT);
        ra.rdi = DATA_VA + 0x180;
        let a = env.start(ra);
        env.wait_advancing(0x180);
        for _ in 0..5 {
            // `start` destroys B's vCPU right after its run returns, while A keeps running.
            let b = env.start(env.regs(GETPID));
            assert_eq!(b.wait().0, Ok(Exit::Syscall));
            let idle = env.plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
            env.plat.destroy_vcpu(idle).expect("destroy never-run vCPU");
        }
        assert!(a.still_running());
        env.wait_advancing(0x180);
        assert_eq!(a.kick_and_wait(env.plat.as_ref()), Ok(Exit::Kicked));
    }

    pub fn destroy_space_with_live_vcpus<P: Platform + 'static>(plat: Arc<P>) {
        let mut env = Env::new(plat);
        let mut ra = env.regs(SPIN_COUNT);
        let mut rb = env.regs(SPIN_COUNT);
        ra.rdi = DATA_VA + 0x1c0;
        rb.rdi = DATA_VA + 0x1c8;
        let a = env.start(ra);
        let b = env.start(rb);
        env.wait_advancing(0x1c0);
        env.wait_advancing(0x1c8);
        let t0 = Instant::now();
        env.destroy_space()
            .expect("destroy_address_space with live vCPUs");
        let (ea, _) = a.wait();
        let (eb, _) = b.wait();
        assert!(
            ea.is_err(),
            "run on a destroyed space must fail, got {ea:?}"
        );
        assert!(
            eb.is_err(),
            "run on a destroyed space must fail, got {eb:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "teardown took {:?}",
            t0.elapsed()
        );
    }
}

fn kvm_or_skip() -> Option<Arc<rvisor_kernel_platform::KvmPlatform>> {
    match rvisor_kernel_platform::KvmPlatform::new() {
        Ok(k) => Some(Arc::new(k)),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping: /dev/kvm unavailable");
            None
        }
        Err(e) => panic!("KvmPlatform::new: {e:?}"),
    }
}

fn systrap_mt() -> Arc<SeccompTrapPlatform> {
    Arc::new(SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new"))
}

fn ptrace_mt() -> Arc<rvisor_kernel_platform::PtracePlatform> {
    Arc::new(rvisor_kernel_platform::PtracePlatform::new().expect("PtracePlatform::new"))
}

#[test]
fn systrap_x86_64_mt_vcpus_of_one_space_run_concurrently() {
    mt::concurrent_handshake(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_mm_ops_complete_while_a_vcpu_spins() {
    mt::mm_ops_while_vcpu_spins(systrap_mt(), Duration::from_secs(1));
}

#[test]
fn systrap_x86_64_mt_protect_and_unmap_revoke_a_running_vcpu() {
    mt::protect_unmap_revoke_running_vcpu(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_kick_targets_only_its_vcpu() {
    mt::kick_targets_only_its_vcpu(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_destroy_vcpu_while_another_runs() {
    mt::destroy_vcpu_while_another_runs(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_destroy_address_space_with_live_vcpus() {
    mt::destroy_space_with_live_vcpus(systrap_mt());
}

/// What a `vfork` child that calls `execve` does to its parent's stub: its vCPU runs in the
/// parent's space, gets a new FP image, runs in another space and is destroyed.
#[test]
fn systrap_x86_64_vcpu_that_leaves_a_space_releases_its_thread_there() {
    let plat = systrap_mt();
    let parent = mt::Env::new(Arc::clone(&plat));
    let image = mt::Env::new(Arc::clone(&plat));
    for _ in 0..4 {
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut fp = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut fp).expect("get_fp_state");
        plat.set_fp_state(vcpu, &fp).expect("set_fp_state");
        let mut r = parent.regs(mt::GETPID);
        assert_eq!(plat.run(vcpu, parent.space, &mut r), Ok(Exit::Syscall));
        plat.set_fp_state(vcpu, &fp)
            .expect("set_fp_state at execve");
        let mut r = image.regs(mt::GETPID);
        assert_eq!(plat.run(vcpu, image.space, &mut r), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    }
    let threads = plat.debug_vcpu_threads(parent.space);
    assert_eq!(
        threads.len(),
        1,
        "sequential children reuse one thread of the parent's stub: {threads:?}"
    );
}

/// One MM thread plus one vCPU thread per concurrently running vCPU, tids taken from the
/// kernel, every thread under seccomp (the MM thread with one filter, vCPU threads with
/// the inherited MM-thread filter plus their own), and idle threads reused.
#[test]
fn systrap_x86_64_mt_per_thread_tids_filters_and_reuse() {
    let plat = systrap_mt();
    let env = mt::Env::new(Arc::clone(&plat));
    let mut r = env.regs(mt::SPIN_COUNT);
    r.rdi = mt::DATA_VA + 0x200;
    let spinner = env.start(r);
    env.wait_advancing(0x200);
    for _ in 0..3 {
        assert_eq!(env.start(env.regs(mt::GETPID)).wait().0, Ok(Exit::Syscall));
    }

    let threads = plat.debug_vcpu_threads(env.space);
    assert_eq!(
        threads.iter().map(|&(s, _)| s).collect::<Vec<_>>(),
        [0, 1],
        "the spinner holds slot 0; sequential runs beside it reuse slot 1"
    );
    let pid = plat.stub_pid(env.space).expect("stub pid");
    let mut tasks: Vec<i32> = fs::read_dir(format!("/proc/{pid}/task"))
        .expect("tasks")
        .map(|e| e.unwrap().file_name().to_str().unwrap().parse().unwrap())
        .collect();
    tasks.sort_unstable();
    let mut expected: Vec<i32> = threads.iter().map(|&(_, t)| t).chain([pid]).collect();
    expected.sort_unstable();
    assert_eq!(
        tasks, expected,
        "MM thread + one thread per slot, tids from the kernel"
    );
    let slot0_tid = threads
        .iter()
        .find(|&&(slot, _)| slot == 0)
        .map(|&(_, tid)| tid);
    for tid in tasks {
        let status = fs::read_to_string(format!("/proc/{pid}/task/{tid}/status")).expect("status");
        assert!(
            status.lines().any(|l| l.trim() == "Seccomp:\t2"),
            "thread {tid} must run under a seccomp filter"
        );
        let filters = status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:"))
            .map(|v| v.trim().parse::<u32>().unwrap());
        if let Some(n) = filters {
            let expected = if tid == pid || Some(tid) == slot0_tid {
                1
            } else {
                2
            };
            assert_eq!(n, expected, "thread {tid} filter count");
        }
    }
    assert_eq!(spinner.kick_and_wait(plat.as_ref()), Ok(Exit::Kicked));
}

#[test]
fn ptrace_x86_64_mt_vcpus_of_one_space_run_concurrently() {
    mt::concurrent_handshake(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_mm_ops_complete_while_a_vcpu_spins() {
    mt::mm_ops_while_vcpu_spins(ptrace_mt(), Duration::from_secs(5));
}

#[test]
fn ptrace_x86_64_mt_protect_and_unmap_revoke_a_running_vcpu() {
    mt::protect_unmap_revoke_running_vcpu(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_kick_targets_only_its_vcpu() {
    mt::kick_targets_only_its_vcpu(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_destroy_vcpu_while_another_runs() {
    mt::destroy_vcpu_while_another_runs(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_destroy_address_space_with_live_vcpus() {
    mt::destroy_space_with_live_vcpus(ptrace_mt());
}

#[test]
fn kvm_x86_64_mt_vcpus_of_one_space_run_concurrently() {
    if let Some(k) = kvm_or_skip() {
        mt::concurrent_handshake(k);
    }
}

#[test]
fn kvm_x86_64_mt_mm_ops_complete_while_a_vcpu_spins() {
    if let Some(k) = kvm_or_skip() {
        mt::mm_ops_while_vcpu_spins(k, Duration::from_secs(5));
    }
}

#[test]
fn kvm_x86_64_mt_protect_and_unmap_revoke_a_running_vcpu() {
    if let Some(k) = kvm_or_skip() {
        mt::protect_unmap_revoke_running_vcpu(k);
    }
}

#[test]
fn kvm_x86_64_mt_kick_targets_only_its_vcpu() {
    if let Some(k) = kvm_or_skip() {
        mt::kick_targets_only_its_vcpu(k);
    }
}

#[test]
fn kvm_x86_64_mt_destroy_vcpu_while_another_runs() {
    if let Some(k) = kvm_or_skip() {
        mt::destroy_vcpu_while_another_runs(k);
    }
}

#[test]
fn kvm_x86_64_mt_destroy_address_space_with_live_vcpus() {
    if let Some(k) = kvm_or_skip() {
        mt::destroy_space_with_live_vcpus(k);
    }
}

/// The stub caches backing fds across `map` calls. A released backing must never be
/// served again (even when the warden reuses its fd number), and the stub's fd table
/// stays bounded.
#[test]
fn systrap_x86_64_map_fd_cache_is_never_stale_and_bounded() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code = host.alloc_backing(PAGE_SIZE as usize).expect("code");
    // mov rax, [rdi]; mov eax, 39; syscall  (loaded value comes back in rbx)
    write_region_bytes(
        code.base,
        0,
        &[0x48, 0x8b, 0x1f, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );
    let code_va = 0x00e0_0000u64;
    let data_va = 0x00e1_0000u64;
    map_backing(
        &plat,
        space,
        code_va,
        code.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let pid = plat.stub_pid(space).expect("pid");
    for round in 0..100u64 {
        let data = host.alloc_backing(PAGE_SIZE as usize).expect("data");
        write_region_u64(data.base, 0, 0x5eed_0000 + round);
        map_backing(&plat, space, data_va, data.id, 0, PAGE_SIZE, Prot::READ).expect("map data");
        let mut regs = X86_64::init_user_regs(code_va, 0x00e2_0000);
        regs.rdi = data_va;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(
            regs.rbx,
            0x5eed_0000 + round,
            "round {round}: guest saw a stale backing"
        );
        plat.unmap(space, GuestRange::new(data_va, PAGE_SIZE))
            .expect("unmap");
        host.release_region(data.id).expect("release");
    }
    let fds = fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("stub fds")
        .count();
    assert!(fds <= 66, "stub fd table must stay bounded, has {fds} fds");

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code.id).expect("release code");
}

/// Regression for forged MM completions: while another vCPU of the space keeps copying
/// `mm_seq` into the RW ack hint and `mm_arg0` into the RW result, `protect` must still
/// revoke access before returning, and back-to-back maps must never skip or mix requests.
#[test]
fn systrap_x86_64_mt_forged_mm_completions_do_not_skip_or_mix_requests() {
    let plat = systrap_mt();
    let env = mt::Env::new(Arc::clone(&plat));
    let layout = plat.debug_stub_layout(env.space).expect("layout");
    let mut r = env.regs(mt::FORGER);
    r.rdi = layout.mm_req_addr;
    r.rsi = layout.proc_shm_addr;
    let forger = env.start(r);
    std::thread::sleep(Duration::from_millis(5));
    assert!(forger.still_running());

    let probe = GuestRange::new(mt::PROBE_VA, PAGE_SIZE);
    let rw = Prot::READ.union(Prot::WRITE);
    for round in 0..3u64 {
        mt::revoke_running(
            &env,
            mt::READ_PROBE,
            0x240 + 8 * round,
            Access::READ,
            || {
                plat.protect(env.space, probe, Prot::NONE)
                    .expect("protect NONE")
            },
        );
        plat.protect(env.space, probe, rw).expect("restore probe");
    }

    let (x, y) = (0x00d5_0000u64, 0x00d6_0000u64);
    for round in 0..20u64 {
        let a = env
            .host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("backing A");
        let b = env
            .host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("backing B");
        write_region_u64(a.base, 0, 0xaaaa_0000 + round);
        write_region_u64(b.base, 0, 0xbbbb_0000 + round);
        map_backing(plat.as_ref(), env.space, x, a.id, 0, PAGE_SIZE, Prot::READ).expect("map A");
        map_backing(plat.as_ref(), env.space, y, b.id, 0, PAGE_SIZE, Prot::READ).expect("map B");
        for (va, want) in [(x, 0xaaaa_0000 + round), (y, 0xbbbb_0000 + round)] {
            let mut r = env.regs(mt::READ_ONE);
            r.rdi = va;
            let (exit, out) = env.start(r).wait();
            assert_eq!(exit, Ok(Exit::Syscall));
            assert_eq!(out.rbx, want, "round {round}: wrong backing at {va:#x}");
        }
        plat.unmap(env.space, GuestRange::new(x, PAGE_SIZE))
            .expect("unmap X");
        plat.unmap(env.space, GuestRange::new(y, PAGE_SIZE))
            .expect("unmap Y");
        env.host.release_region(a.id).expect("release A");
        env.host.release_region(b.id).expect("release B");
    }
    assert!(forger.still_running());
    assert_eq!(forger.kick_and_wait(plat.as_ref()), Ok(Exit::Kicked));
}
