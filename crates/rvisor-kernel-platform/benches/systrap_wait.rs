//! Linux (x86-64 and arm64) `SeccompTrapPlatform` hand-off wait policy benchmark.
//!
//! Every guest trap is a hand-off from a stub thread to a warden thread and back, and each
//! side waits for the other. This benchmark compares wait policies in one invocation while
//! producing the CPU contention itself: it pins itself to the first k CPUs it is allowed
//! (k in 1, 2, 4, all) and, for each k, measures
//! - `idle`: one sandbox, nothing else on the k CPUs,
//! - `split` (k >= 2): one sandbox, its warden thread pinned to the first of the k CPUs and
//!   its stub process to the last, so the two always have a CPU each (the idle-host case
//!   on a host that is never idle),
//! - `burn`: one sandbox beside [`BURNERS_PER_CPU`] busy threads per CPU,
//! - `pack`: [`SANDBOXES_PER_CPU`] sandboxes per CPU, all running the same loop.
//!
//! Each cell runs every policy of [`policies`]: fixed spins, pure futex and adaptive spins
//! (`SeccompTrapConfig::adaptive`). Per cell it reports the latency of one event (p50, p99,
//! mean), and the CPU time the warden thread and the stub process spent per event (thread
//! CPU clock and
//! `/proc/<pid>/task/*/schedstat`). A `runsc --platform=systrap` row runs the `syscall` loop
//! of `benches/guests/scoreboard_guest.c` under the same pinning and load (mean only: the
//! guest times the whole loop; its CPU is the children's `getrusage` minus a `noop` run).
//!
//! Workloads (rvisor rows; `runsc` runs `tight` only):
//! - `tight`: `getpid` in a loop,
//! - `compute`: ~200 us of guest computation before every `getpid`,
//! - `burst`: ~2 ms of guest computation, then 64 `getpid`s,
//! - `wblock`: 64 `getpid`s, then the warden thread sleeps 2 ms before resuming the guest,
//! - `fault`: the guest stores to 64 pages in turn; each `#PF` is one event (`run` plus the
//!   warden's `map` of the page), then a `getpid` after which the warden unmaps them,
//! - `mm`: no guest code; one event is one `map`, `protect` or `unmap` RPC of a 4 KiB page.
//!
//! `cargo bench -p rvisor-kernel-platform --bench systrap_wait [-- --cpus 1,2,4,32] [--sigsys]`
//! (`--sigsys`: syscall-site patching off, so every `getpid` takes the `SIGSYS` path)

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("systrap_wait benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use std::fs;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch as _;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};

    use arch::{A, Regs, syscall3};

    /// Everything architecture-specific: host syscalls, guest code and registers, and the
    /// patched-exit counters. Another architecture adds its own `arch` module and enables
    /// `main` for itself; the rest of the harness stays as it is.
    #[cfg(target_arch = "x86_64")]
    mod arch {
        use core::arch::asm;

        use rvisor_kernel_core::{SpaceId, VcpuId};
        use rvisor_kernel_platform::SeccompTrapPlatform;

        pub use rvisor_kernel_arch::x86_64::{UserRegs as Regs, X86_64 as A};

        pub const SYS_GETRUSAGE: usize = 98;
        pub const SYS_SCHED_SETAFFINITY: usize = 203;
        pub const SYS_SCHED_GETAFFINITY: usize = 204;
        pub const SYS_CLOCK_GETTIME: usize = 228;

        pub fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
            let ret: isize;
            // SAFETY: Callers pass pointers to live local buffers of the size the syscall expects.
            unsafe {
                asm!(
                    "syscall",
                    inlateout("rax") nr as isize => ret,
                    in("rdi") a0,
                    in("rsi") a1,
                    in("rdx") a2,
                    out("rcx") _,
                    out("r11") _,
                    options(nostack)
                );
            }
            ret
        }

        /// `.s: mov ecx, compute; .c: dec rcx; jnz .c; mov ebx, burst; .b: mov eax, 39;
        /// syscall; dec rbx; jnz .b; jmp .s`
        pub fn syscall_loop(compute: u32, burst: u32) -> Vec<u8> {
            let mut code = vec![0xb9];
            code.extend_from_slice(&compute.to_le_bytes());
            code.extend_from_slice(&[0x48, 0xff, 0xc9, 0x75, 0xfb, 0xbb]);
            code.extend_from_slice(&burst.to_le_bytes());
            code.extend_from_slice(&[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]);
            code.extend_from_slice(&[0x48, 0xff, 0xcb, 0x75, 0xf4, 0xeb, 0xe3]);
            code
        }

        /// With `rdi` = `rdx` = start and `rsi` = end (see [`fault_regs`]):
        /// `.l: mov byte [rdi], 1; add rdi, 4096; cmp rdi, rsi; jb .l; mov rdi, rdx;
        /// mov eax, 39; syscall; jmp .l`
        pub fn fault_loop() -> Vec<u8> {
            vec![
                0xc6, 0x07, 0x01, 0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, 0x48, 0x39, 0xf7, 0x72,
                0xf1, 0x48, 0x89, 0xd7, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xe5,
            ]
        }

        pub fn fault_regs(regs: &mut Regs, start: u64, end: u64) {
            regs.rdi = start;
            regs.rsi = end;
            regs.rdx = start;
        }

        /// Syscall exits through a patched site, and all syscall exits, of `space`.
        pub fn patched_exits(plat: &SeccompTrapPlatform, space: SpaceId) -> (u64, u64) {
            let ut = plat.debug_usertrap_stats(space).unwrap_or_default();
            (
                ut.patched_exits,
                ut.patched_exits + ut.sigsys_exits + ut.ud_exits,
            )
        }

        /// Processes whose tasks run `vcpu` of `space`: the stub (vCPU threads are its threads).
        pub fn stub_pids(plat: &SeccompTrapPlatform, space: SpaceId, _vcpu: VcpuId) -> Vec<i32> {
            plat.stub_pid(space).into_iter().collect()
        }
    }

    #[cfg(target_arch = "aarch64")]
    mod arch {
        use core::arch::asm;

        use rvisor_kernel_core::{SpaceId, VcpuId};
        use rvisor_kernel_platform::SeccompTrapPlatform;

        pub use rvisor_kernel_arch::arm64::{Arm64 as A, Regs};

        pub const SYS_GETRUSAGE: usize = 165;
        pub const SYS_SCHED_SETAFFINITY: usize = 122;
        pub const SYS_SCHED_GETAFFINITY: usize = 123;
        pub const SYS_CLOCK_GETTIME: usize = 113;

        pub fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
            let ret: isize;
            // SAFETY: Callers pass pointers to live local buffers of the size the syscall expects.
            unsafe {
                asm!(
                    "svc #0",
                    in("x8") nr,
                    inlateout("x0") a0 as isize => ret,
                    in("x1") a1,
                    in("x2") a2,
                    options(nostack)
                );
            }
            ret
        }

        fn words(w: &[u32]) -> Vec<u8> {
            w.iter().flat_map(|w| w.to_le_bytes()).collect()
        }

        /// `.s: mov w1, compute; .c: subs x1, x1, 1; b.ne .c; mov w2, burst;
        /// .b: mov x8, 172; svc 0; subs x2, x2, 1; b.ne .b; b .s`
        ///
        /// Both `compute` and `burst` must be `>= 1` (`subs` decrements before testing).
        pub fn syscall_loop(compute: u32, burst: u32) -> Vec<u8> {
            let movz = |rd: u32, v: u32| 0x5280_0000 | ((v & 0xffff) << 5) | rd;
            let movk = |rd: u32, v: u32| 0x72a0_0000 | ((v >> 16) << 5) | rd;
            words(&[
                movz(1, compute),
                movk(1, compute),
                0xf100_0421,
                0x54ff_ffe1,
                movz(2, burst),
                movk(2, burst),
                0xd280_1588,
                0xd400_0001,
                0xf100_0442,
                0x54ff_ffa1,
                0x17ff_fff6,
            ])
        }

        /// With `x3` = `x5` = start and `x4` = end (see [`fault_regs`]):
        /// `.l: strb wzr, [x3]; add x3, x3, 4096; cmp x3, x4; b.lo .l; mov x3, x5;
        /// mov x8, 172; svc 0; b .l`
        pub fn fault_loop() -> Vec<u8> {
            words(&[
                0x3900_007f,
                0x9140_0463,
                0xeb04_007f,
                0x54ff_ffa3,
                0xaa05_03e3,
                0xd280_1588,
                0xd400_0001,
                0x17ff_fff9,
            ])
        }

        pub fn fault_regs(regs: &mut Regs, start: u64, end: u64) {
            regs.pt.x[3] = start;
            regs.pt.x[4] = end;
            regs.pt.x[5] = start;
        }

        /// arm64 does not patch syscall sites.
        pub fn patched_exits(_plat: &SeccompTrapPlatform, _space: SpaceId) -> (u64, u64) {
            (0, 0)
        }

        /// Processes whose tasks run `vcpu` of `space`: the stub, and the vCPU thread, which
        /// is its own thread group.
        pub fn stub_pids(plat: &SeccompTrapPlatform, space: SpaceId, vcpu: VcpuId) -> Vec<i32> {
            let vcpu = plat.debug_vcpu_slot(space, vcpu).map(|s| s.tid);
            plat.stub_pid(space).into_iter().chain(vcpu).collect()
        }
    }

    const PAGE: u64 = 4096;
    const CODE_VA: u64 = 0x40_0000;
    const STACK_TOP: u64 = 0x50_0000;

    const WARMUP: Duration = Duration::from_millis(50);
    const WINDOW: Duration = Duration::from_millis(400);
    const BURNERS_PER_CPU: usize = 2;
    const SANDBOXES_PER_CPU: usize = 2;
    const RUNSC_ITERS: u64 = 20_000;
    const RUNSC_TIMEOUT: Duration = Duration::from_secs(120);

    const BURST_LEN: u32 = 64;
    const COMPUTE_ITERS: u32 = 1_000_000;
    const BURST_COMPUTE_ITERS: u32 = 10_000_000;
    const WARDEN_BLOCK: Duration = Duration::from_millis(2);

    const FAULT_PAGES: u64 = 64;
    const FAULT_VA: u64 = 0x80_0000;

    /// `--sigsys`: syscall-site patching off, so every `getpid` is a `SIGSYS` trap.
    fn sigsys() -> bool {
        std::env::args().any(|a| a == "--sigsys")
    }

    fn policies() -> Vec<(&'static str, SeccompTrapConfig)> {
        let patch = if sigsys() {
            0
        } else {
            SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD
        };
        let all = vec![
            ("spin 50us", SeccompTrapConfig::with_spin_ns(50_000)),
            ("spin 10us", SeccompTrapConfig::with_spin_ns(10_000)),
            ("spin 5us", SeccompTrapConfig::with_spin_ns(5_000)),
            ("spin 2us", SeccompTrapConfig::with_spin_ns(2_000)),
            ("futex", SeccompTrapConfig::pure_futex()),
            ("adapt 50us", SeccompTrapConfig::adaptive_spin_ns(50_000)),
            ("adapt 20us", SeccompTrapConfig::adaptive_spin_ns(20_000)),
            ("adapt 10us", SeccompTrapConfig::adaptive_spin_ns(10_000)),
            ("adapt 5us", SeccompTrapConfig::adaptive_spin_ns(5_000)),
        ];
        all.into_iter()
            .map(|(label, c)| (label, c.with_patch_threshold(patch)))
            .collect()
    }

    // -----------------------------------------------------------------------
    // Raw host facilities (the crate has no libc)
    // -----------------------------------------------------------------------

    const CLOCK_THREAD_CPUTIME_ID: usize = 3;
    const RUSAGE_CHILDREN: usize = -1isize as usize;
    const CPU_MASK_WORDS: usize = 16;

    fn allowed_cpus() -> Vec<usize> {
        let mut mask = [0u64; CPU_MASK_WORDS];
        let ret = syscall3(
            arch::SYS_SCHED_GETAFFINITY,
            0,
            core::mem::size_of_val(&mask),
            mask.as_mut_ptr() as usize,
        );
        assert!(ret > 0, "sched_getaffinity: {ret}");
        (0..CPU_MASK_WORDS * 64)
            .filter(|&c| mask[c / 64] & (1 << (c % 64)) != 0)
            .collect()
    }

    /// Pins the calling thread; threads and processes it creates afterwards inherit the mask.
    fn pin_to(cpus: &[usize]) {
        pin_tid(0, cpus);
    }

    fn pin_tid(tid: i32, cpus: &[usize]) {
        let mut mask = [0u64; CPU_MASK_WORDS];
        for &c in cpus {
            mask[c / 64] |= 1 << (c % 64);
        }
        let ret = syscall3(
            arch::SYS_SCHED_SETAFFINITY,
            tid as usize,
            core::mem::size_of_val(&mask),
            mask.as_ptr() as usize,
        );
        assert_eq!(ret, 0, "sched_setaffinity");
    }

    fn thread_cpu_ns() -> u64 {
        let mut ts = [0i64; 2];
        let ret = syscall3(
            arch::SYS_CLOCK_GETTIME,
            CLOCK_THREAD_CPUTIME_ID,
            ts.as_mut_ptr() as usize,
            0,
        );
        assert_eq!(ret, 0, "clock_gettime");
        ts[0] as u64 * 1_000_000_000 + ts[1] as u64
    }

    /// User plus system CPU time of every child this process has waited for.
    fn children_cpu_ns() -> u64 {
        let mut ru = [0i64; 18];
        let ret = syscall3(
            arch::SYS_GETRUSAGE,
            RUSAGE_CHILDREN,
            ru.as_mut_ptr() as usize,
            0,
        );
        assert_eq!(ret, 0, "getrusage");
        ((ru[0] + ru[2]) * 1_000_000_000 + (ru[1] + ru[3]) * 1_000) as u64
    }

    /// Every task of the processes `pids`.
    fn tasks(pids: &[i32]) -> Vec<i32> {
        pids.iter()
            .filter_map(|pid| fs::read_dir(format!("/proc/{pid}/task")).ok())
            .flatten()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect()
    }

    /// On-CPU time of every task of `pids` (`schedstat` field 1, nanoseconds).
    fn process_cpu_ns(pids: &[i32]) -> u64 {
        tasks(pids)
            .iter()
            .filter_map(|tid| {
                let stat = fs::read_to_string(format!("/proc/{tid}/schedstat")).ok()?;
                stat.split_whitespace().next()?.parse::<u64>().ok()
            })
            .sum()
    }

    fn loadavg() -> String {
        fs::read_to_string("/proc/loadavg")
            .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Guest workloads
    // -----------------------------------------------------------------------

    #[derive(Copy, Clone, PartialEq)]
    enum Workload {
        Tight,
        Compute,
        Burst,
        WardenBlock,
        Fault,
        Mm,
    }

    impl Workload {
        fn label(self) -> &'static str {
            match self {
                Workload::Tight => "tight",
                Workload::Compute => "compute",
                Workload::Burst => "burst",
                Workload::WardenBlock => "wblock",
                Workload::Fault => "fault",
                Workload::Mm => "mm",
            }
        }

        /// Guest code: `compute` loop iterations, then `burst` `getpid`s, forever; or for
        /// `Fault` a store to each page of the window, then a `getpid` at which the warden
        /// unmaps it.
        fn code(self) -> Vec<u8> {
            match self {
                Workload::Tight | Workload::WardenBlock | Workload::Mm => arch::syscall_loop(1, 1),
                Workload::Compute => arch::syscall_loop(COMPUTE_ITERS, 1),
                Workload::Burst => arch::syscall_loop(BURST_COMPUTE_ITERS, BURST_LEN),
                Workload::Fault => arch::fault_loop(),
            }
        }
    }

    #[derive(Copy, Clone)]
    enum Load {
        Idle,
        Split,
        Burn,
        Pack,
    }

    impl Load {
        fn label(self) -> &'static str {
            match self {
                Load::Idle => "idle",
                Load::Split => "split",
                Load::Burn => "burn",
                Load::Pack => "pack",
            }
        }

        fn sandboxes(self, cpus: usize) -> usize {
            match self {
                Load::Pack => cpus * SANDBOXES_PER_CPU,
                _ => 1,
            }
        }
    }

    struct Burners {
        stop: Arc<AtomicBool>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl Burners {
        fn start(n: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let threads = (0..n)
                .map(|_| {
                    let stop = Arc::clone(&stop);
                    std::thread::spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            core::hint::spin_loop();
                        }
                    })
                })
                .collect();
            Self { stop, threads }
        }
    }

    impl Drop for Burners {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for t in self.threads.drain(..) {
                let _ = t.join();
            }
        }
    }

    // -----------------------------------------------------------------------
    // rvisor rows
    // -----------------------------------------------------------------------

    struct SandboxResult {
        samples: Vec<u64>,
        warden_cpu_ns: u64,
        stub_cpu_ns: u64,
        /// Syscall exits through a patched site, and all syscall exits.
        patched: (u64, u64),
    }

    fn extent(region: RegionId, offset: u64, len: u64) -> MapSource {
        MapSource::Extents(ExtentRun {
            region,
            offset,
            len,
        })
    }

    /// One sampled event: a guest trap, a page fault plus its `map`, or one MM RPC.
    fn step(
        plat: &SeccompTrapPlatform,
        space: SpaceId,
        vcpu: VcpuId,
        regs: &mut Regs,
        workload: Workload,
        data: RegionId,
        n: u64,
    ) {
        let rw = Prot::READ.union(Prot::WRITE);
        match workload {
            Workload::Mm => {
                let range = GuestRange::new(FAULT_VA, PAGE);
                match n % 3 {
                    1 => plat.map(space, range, extent(data, 0, PAGE), rw),
                    2 => plat.protect(space, range, Prot::READ),
                    _ => plat.unmap(space, range),
                }
                .expect("mm rpc");
            }
            Workload::Fault => match plat.run(vcpu, space, regs) {
                Ok(Exit::Fault { addr, .. }) => plat
                    .map(
                        space,
                        GuestRange::new(addr, PAGE),
                        extent(data, addr - FAULT_VA, PAGE),
                        rw,
                    )
                    .expect("map faulting page"),
                Ok(Exit::Syscall) => {
                    plat.unmap(space, GuestRange::new(FAULT_VA, FAULT_PAGES * PAGE))
                        .expect("unmap fault window");
                    A::set_syscall_ret(regs, 1);
                }
                other => panic!("fault loop: {other:?}"),
            },
            _ => {
                assert_eq!(plat.run(vcpu, space, regs), Ok(Exit::Syscall));
                A::set_syscall_ret(regs, 1);
            }
        }
    }

    fn run_sandbox(
        plat: &SeccompTrapPlatform,
        code: RegionId,
        data: RegionId,
        workload: Workload,
        split: Option<(usize, usize)>,
        start: &Barrier,
    ) -> SandboxResult {
        let space = plat.new_address_space().expect("new_address_space");
        plat.map(
            space,
            GuestRange::new(CODE_VA, PAGE),
            extent(code, 0, PAGE),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut regs = A::init_user_regs(CODE_VA, STACK_TOP);
        arch::fault_regs(&mut regs, FAULT_VA, FAULT_VA + FAULT_PAGES * PAGE);
        let block = |n: u64| {
            if workload == Workload::WardenBlock && n.is_multiple_of(u64::from(BURST_LEN)) {
                std::thread::sleep(WARDEN_BLOCK);
            }
        };

        start.wait();
        let mut n = 0u64;
        let warm = Instant::now();
        while warm.elapsed() < WARMUP {
            n += 1;
            step(plat, space, vcpu, &mut regs, workload, data, n);
            block(n);
            if let (1, Some((warden_cpu, stub_cpu))) = (n, split) {
                pin_to(&[warden_cpu]);
                for tid in tasks(&arch::stub_pids(plat, space, vcpu)) {
                    pin_tid(tid, &[stub_cpu]);
                }
            }
        }

        let mut samples = Vec::with_capacity(1 << 16);
        let warden0 = thread_cpu_ns();
        let stub = arch::stub_pids(plat, space, vcpu);
        let stub0 = process_cpu_ns(&stub);
        let begin = Instant::now();
        loop {
            n += 1;
            let t0 = Instant::now();
            if t0.duration_since(begin) >= WINDOW {
                break;
            }
            step(plat, space, vcpu, &mut regs, workload, data, n);
            samples.push(t0.elapsed().as_nanos() as u64);
            block(n);
        }
        let warden_cpu_ns = thread_cpu_ns() - warden0;
        let stub_cpu_ns = process_cpu_ns(&stub) - stub0;
        let patched = arch::patched_exits(plat, space);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        SandboxResult {
            samples,
            warden_cpu_ns,
            stub_cpu_ns,
            patched,
        }
    }

    fn rvisor_row(
        cell: &str,
        policy: &str,
        config: SeccompTrapConfig,
        (code, data): (RegionId, RegionId),
        workload: Workload,
        sandboxes: usize,
        split: Option<(usize, usize)>,
    ) {
        let plat = Arc::new(SeccompTrapPlatform::with_config(config).expect("platform"));
        let start = Arc::new(Barrier::new(sandboxes));
        let handles: Vec<_> = (0..sandboxes)
            .map(|_| {
                let plat = Arc::clone(&plat);
                let start = Arc::clone(&start);
                std::thread::spawn(move || run_sandbox(&plat, code, data, workload, split, &start))
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("sandbox thread"))
            .collect();

        let mut samples: Vec<u64> = results.iter().flat_map(|r| r.samples.clone()).collect();
        if samples.is_empty() {
            println!("{cell} | {policy:<12} | no trap completed in the window");
            return;
        }
        samples.sort_unstable();
        let n = samples.len();
        let us = |ns: u64| ns as f64 / 1e3;
        let mean = samples.iter().sum::<u64>() as f64 / n as f64 / 1e3;
        let warden: u64 = results.iter().map(|r| r.warden_cpu_ns).sum();
        let stub: u64 = results.iter().map(|r| r.stub_cpu_ns).sum();
        let patched: u64 = results.iter().map(|r| r.patched.0).sum();
        let syscalls: u64 = results.iter().map(|r| r.patched.1).sum();
        println!(
            "{cell} | {policy:<12} | p50={:9.2} us | p99={:9.2} us | mean={:9.2} us | cpu/trap={:8.2} us (warden {:7.2} + stub {:7.2}) | traps/s={:9.0} | patched {:3.0}%",
            us(samples[n / 2]),
            us(samples[n * 99 / 100]),
            mean,
            (warden + stub) as f64 / n as f64 / 1e3,
            warden as f64 / n as f64 / 1e3,
            stub as f64 / n as f64 / 1e3,
            n as f64 / WINDOW.as_secs_f64(),
            100.0 * patched as f64 / syscalls.max(1) as f64,
        );
    }

    // -----------------------------------------------------------------------
    // runsc rows
    // -----------------------------------------------------------------------

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("rvisor-systrap-wait-{}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Waits for `child` (killing it at `deadline`) and returns its stdout on success.
    fn finish(mut child: ChildGuard, deadline: Instant) -> Result<String, String> {
        let status = loop {
            match child.0.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => return Err("timed out".into()),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(format!("wait: {e}")),
            }
        };
        let mut out = String::new();
        if let Some(mut stdout) = child.0.stdout.take() {
            let _ = stdout.read_to_string(&mut out);
        }
        if status.success() {
            Ok(out)
        } else {
            Err(format!("exit {status}"))
        }
    }

    fn spawn(cmd: &mut Command) -> Result<ChildGuard, String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(ChildGuard)
            .map_err(|e| format!("spawn: {e}"))
    }

    fn compile_guest(dir: &Path) -> Result<PathBuf, String> {
        let src =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("benches/guests/scoreboard_guest.c");
        let bin = dir.join("scoreboard_guest");
        let mut cc = Command::new("cc");
        cc.args(["-O2", "-static", "-nostdlib", "-no-pie"])
            .args(["-fno-stack-protector", "-fno-builtin", "-o"])
            .arg(&bin)
            .arg(&src);
        finish(spawn(&mut cc)?, Instant::now() + RUNSC_TIMEOUT)?;
        Ok(bin)
    }

    fn runsc_version() -> Option<String> {
        let out = Command::new("runsc").arg("--version").output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        Some(text.lines().map(str::trim).collect::<Vec<_>>().join("; "))
    }

    /// Runs `n` concurrent `runsc do <guest> <args>`; returns their stdouts and the CPU time
    /// of everything they waited for.
    fn runsc_do(
        dir: &Path,
        guest: &Path,
        args: &[&str],
        n: usize,
    ) -> Result<(Vec<String>, u64), String> {
        let cpu0 = children_cpu_ns();
        let deadline = Instant::now() + RUNSC_TIMEOUT;
        let children: Vec<_> = (0..n)
            .map(|i| {
                spawn(
                    Command::new("runsc")
                        .arg(format!(
                            "--root={}",
                            dir.join(format!("root-{i}")).display()
                        ))
                        .args(["--rootless", "--network=none", "--platform=systrap", "do"])
                        .arg(guest)
                        .args(args),
                )
            })
            .collect();
        let outs: Result<Vec<_>, _> = children.into_iter().map(|c| finish(c?, deadline)).collect();
        Ok((outs?, children_cpu_ns() - cpu0))
    }

    fn runsc_row(cell: &str, dir: &Path, guest: &Path, sandboxes: usize) {
        let iters = RUNSC_ITERS.to_string();
        let run = || -> Result<(f64, f64), String> {
            let (_, noop_cpu) = runsc_do(dir, guest, &["noop"], sandboxes)?;
            let (outs, cpu) = runsc_do(dir, guest, &["syscall", &iters], sandboxes)?;
            let mut total = 0.0;
            for out in &outs {
                let ns = out
                    .split_whitespace()
                    .find_map(|tok| tok.strip_prefix("syscall_ns="))
                    .and_then(|v| v.parse::<f64>().ok())
                    .ok_or_else(|| format!("no syscall_ns in {out:?}"))?;
                total += ns;
            }
            let traps = (RUNSC_ITERS * sandboxes as u64) as f64;
            Ok((
                total / sandboxes as f64 / 1e3,
                cpu.saturating_sub(noop_cpu) as f64 / traps / 1e3,
            ))
        };
        match run() {
            Ok((mean, cpu)) => println!(
                "{cell} | {:<12} | p50={:>9} us | p99={:>9} us | mean={mean:9.2} us | cpu/trap={cpu:8.2} us (children rusage minus a noop run)",
                "runsc", "-", "-"
            ),
            Err(e) => println!("{cell} | {:<12} | unavailable: {e}", "runsc"),
        }
    }

    // -----------------------------------------------------------------------
    // Driver
    // -----------------------------------------------------------------------

    /// One CPU set: runs in a child process so the stub spawner thread and every stub
    /// inherit the pinning.
    fn cell(guest: Option<&Path>) {
        let set = allowed_cpus();
        let cpus = set.len();
        let host = LinuxHost::new();
        let tmp = TempDir::new();
        for load in [Load::Idle, Load::Split, Load::Burn, Load::Pack] {
            let split = matches!(load, Load::Split).then(|| (set[0], set[cpus - 1]));
            if split.is_some() && cpus < 2 {
                continue;
            }
            let workloads: &[Workload] = match load {
                Load::Idle => &[
                    Workload::Tight,
                    Workload::Compute,
                    Workload::Burst,
                    Workload::WardenBlock,
                    Workload::Fault,
                    Workload::Mm,
                ],
                Load::Split => &[Workload::Tight, Workload::Burst, Workload::Mm],
                _ => &[Workload::Tight],
            };
            let sandboxes = load.sandboxes(cpus);
            let _burners =
                matches!(load, Load::Burn).then(|| Burners::start(cpus * BURNERS_PER_CPU));
            for &workload in workloads {
                let cell = format!("cpus={cpus:<2} {:<5} {:<7}", load.label(), workload.label());
                let code = host.alloc_backing(PAGE as usize).expect("alloc code");
                let data = host
                    .alloc_backing((FAULT_PAGES * PAGE) as usize)
                    .expect("alloc data");
                let bytes = workload.code();
                // SAFETY: `code.base` is a fresh writable page; `bytes` is far shorter.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        code.base as *mut u8,
                        bytes.len(),
                    );
                }
                for (label, config) in policies() {
                    rvisor_row(
                        &cell,
                        label,
                        config,
                        (code.id, data.id),
                        workload,
                        sandboxes,
                        split,
                    );
                }
                host.release_region(code.id).expect("release code");
                host.release_region(data.id).expect("release data");
                if let (Workload::Tight, Some(guest), None) = (workload, guest, split) {
                    runsc_row(&cell, &tmp.0, guest, sandboxes);
                }
            }
        }
        println!("cpus={cpus:<2} done | loadavg {}", loadavg());
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--cell") {
            return cell(args.get(i + 1).map(Path::new));
        }

        let allowed = allowed_cpus();
        let tmp = TempDir::new();
        let runsc = runsc_version();
        let guest = runsc.as_ref().and_then(|_| match compile_guest(&tmp.0) {
            Ok(bin) => Some(bin),
            Err(e) => {
                println!("runsc guest: cc failed ({e}); runsc rows skipped");
                None
            }
        });
        println!("=== SeccompTrapPlatform hand-off wait policies ===");
        println!(
            "allowed CPUs: {} | loadavg {} | window {} ms after {} ms warm-up | burn = {BURNERS_PER_CPU} busy threads per CPU | pack = {SANDBOXES_PER_CPU} sandboxes per CPU",
            allowed.len(),
            loadavg(),
            WINDOW.as_millis(),
            WARMUP.as_millis(),
        );
        println!(
            "runsc: {}",
            runsc.as_deref().unwrap_or("not found (rows skipped)")
        );
        #[cfg(target_arch = "x86_64")]
        println!(
            "rvisor syscall path: {}",
            if sigsys() {
                "SIGSYS trap only (--sigsys)".to_string()
            } else {
                format!(
                    "patched after {} traps when the host has FSGSBASE",
                    SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD
                )
            }
        );
        #[cfg(target_arch = "aarch64")]
        println!("rvisor syscall path: SIGSYS trap only (arm64 does not patch syscall sites)");

        let exe = std::env::current_exe().expect("current_exe");
        let mut sizes = match args.iter().position(|a| a == "--cpus") {
            Some(i) => args[i + 1]
                .split(',')
                .map(|k| k.parse().expect("--cpus k,k,..."))
                .collect(),
            None => vec![1, 2, 4, allowed.len()],
        };
        sizes.retain(|&k| k <= allowed.len());
        sizes.dedup();
        for k in sizes {
            let set = &allowed[..k];
            let siblings: Vec<String> = set
                .iter()
                .take(4)
                .map(|c| {
                    fs::read_to_string(format!(
                        "/sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list"
                    ))
                    .map(|s| format!("cpu{c}:[{}]", s.trim()))
                    .unwrap_or_default()
                })
                .collect();
            println!();
            println!(
                "--- {k} CPU(s); SMT siblings of the first: {} ---",
                siblings.join(" ")
            );
            pin_to(set);
            let mut cmd = Command::new(&exe);
            if sigsys() {
                cmd.arg("--sigsys");
            }
            cmd.arg("--cell");
            if let Some(guest) = &guest {
                cmd.arg(guest);
            }
            let status = cmd.status().expect("spawn cell");
            pin_to(&allowed);
            assert!(status.success(), "cell for {k} CPU(s) failed: {status}");
        }
    }
}
