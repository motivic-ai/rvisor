//! x86-64 `SeccompTrapPlatform` multi-vCPU benchmark.
//!
//! Measures in one optimised invocation:
//! 1. single-vCPU `SYS_getpid` trap round trip (p50),
//! 2. 4 KiB `map` / `protect` / `unmap` on an idle space (p50),
//! 3. the same three operations while another vCPU of the same space spins in guest code
//!    (the spinner traps once per ~2M loop iterations so a serialising backend still finishes),
//! 4. aggregate `SYS_getpid` throughput with 1, 2, 4 and 8 vCPUs running in one space.
//!
//! `cargo bench -p rvisor-kernel-platform --bench systrap_mt`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("systrap_mt benchmark requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::X86_64;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};

    const PAGE: u64 = 4096;
    const CODE_VA: u64 = 0x40_0000;
    const SPIN_VA: u64 = 0x41_0000;
    const DATA_VA: u64 = 0x60_0000;
    const STACK_TOP: u64 = 0x50_0000;

    const TRAP_WARMUP: usize = 500;
    const TRAP_ITERS: usize = 10_000;
    const MM_WARMUP: usize = 50;
    const MM_ITERS: usize = 500;
    const MM_SPIN_ITERS: usize = 200;
    const MM_SPIN_BUDGET: Duration = Duration::from_secs(20);
    const THROUGHPUT_WINDOW: Duration = Duration::from_millis(500);
    const THROUGHPUT_VCPUS: [usize; 4] = [1, 2, 4, 8];

    /// `.l: mov eax, 39; syscall; jmp .l`
    const GETPID_LOOP: [u8; 9] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7];
    /// `.s: mov ecx, 2_000_000; .l: dec rcx; jnz .l; mov eax, 39; syscall; jmp .s`
    #[rustfmt::skip]
    const SPIN_LOOP: [u8; 19] = [
        0xb9, 0x80, 0x84, 0x1e, 0x00, // mov ecx, 2_000_000
        0x48, 0xff, 0xc9,             // dec rcx
        0x75, 0xfb,                   // jnz -5
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05,                   // syscall
        0xeb, 0xed,                   // jmp -19
    ];

    struct Stats {
        p50_us: f64,
        p99_us: f64,
        mean_us: f64,
        n: usize,
    }

    fn summarize(samples: &mut [u64]) -> Stats {
        samples.sort_unstable();
        let n = samples.len();
        let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
        Stats {
            p50_us: samples[n / 2] as f64 / 1e3,
            p99_us: samples[(n * 99) / 100] as f64 / 1e3,
            mean_us: (sum as f64 / n as f64) / 1e3,
            n,
        }
    }

    fn map_page(
        plat: &dyn Platform,
        space: SpaceId,
        va: u64,
        region: RegionId,
        off: u64,
        prot: Prot,
    ) {
        plat.map(
            space,
            GuestRange::new(va, PAGE),
            MapSource::Extents(ExtentRun {
                region,
                offset: off,
                len: PAGE,
            }),
            prot,
        )
        .expect("map");
    }

    fn new_vcpu(plat: &dyn Platform) -> VcpuId {
        plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu")
    }

    fn bench_getpid(plat: &dyn Platform, space: SpaceId) -> Stats {
        let vcpu = new_vcpu(plat);
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        let mut samples = Vec::with_capacity(TRAP_ITERS);
        for i in 0..(TRAP_WARMUP + TRAP_ITERS) {
            let t0 = Instant::now();
            let exit = plat.run(vcpu, space, &mut regs).expect("run");
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(exit, Exit::Syscall);
            regs.rax = 1;
            if i >= TRAP_WARMUP {
                samples.push(dt);
            }
        }
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        summarize(&mut samples)
    }

    fn bench_mm(
        plat: &dyn Platform,
        space: SpaceId,
        region: RegionId,
        warmup: usize,
        iters: usize,
        budget: Option<Duration>,
    ) -> (Stats, Stats, Stats) {
        let range = GuestRange::new(DATA_VA, PAGE);
        let (mut m, mut p, mut u) = (Vec::new(), Vec::new(), Vec::new());
        let start = Instant::now();
        for i in 0..(warmup + iters) {
            let t0 = Instant::now();
            map_page(
                plat,
                space,
                DATA_VA,
                region,
                0,
                Prot::READ.union(Prot::WRITE),
            );
            let t1 = Instant::now();
            plat.protect(space, range, Prot::READ).expect("protect");
            let t2 = Instant::now();
            plat.unmap(space, range).expect("unmap");
            let t3 = Instant::now();
            if i >= warmup {
                m.push((t1 - t0).as_nanos() as u64);
                p.push((t2 - t1).as_nanos() as u64);
                u.push((t3 - t2).as_nanos() as u64);
            }
            if budget.is_some_and(|b| start.elapsed() > b) && m.len() >= 10 {
                break;
            }
        }
        (summarize(&mut m), summarize(&mut p), summarize(&mut u))
    }

    fn bench_mm_while_spinning(
        plat: &Arc<SeccompTrapPlatform>,
        space: SpaceId,
        region: RegionId,
    ) -> (Stats, Stats, Stats, u64) {
        let spinner = new_vcpu(plat.as_ref());
        let stop = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Barrier::new(2));
        let handle = {
            let plat = Arc::clone(plat);
            let stop = Arc::clone(&stop);
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                let mut regs = X86_64::init_user_regs(SPIN_VA, STACK_TOP);
                let mut traps = 0u64;
                started.wait();
                while !stop.load(Ordering::Acquire) {
                    match plat.run(spinner, space, &mut regs).expect("spinner run") {
                        Exit::Syscall => traps += 1,
                        Exit::Kicked => {}
                        other => panic!("spinner: unexpected exit {other:?}"),
                    }
                }
                traps
            })
        };
        started.wait();
        std::thread::sleep(Duration::from_millis(5));
        let (m, p, u) = bench_mm(
            plat.as_ref(),
            space,
            region,
            5,
            MM_SPIN_ITERS,
            Some(MM_SPIN_BUDGET),
        );
        stop.store(true, Ordering::Release);
        plat.kick(spinner).expect("kick spinner");
        let traps = handle.join().expect("spinner join");
        plat.destroy_vcpu(spinner).expect("destroy spinner");
        (m, p, u, traps)
    }

    /// vCPU `i` runs in `spaces[i % spaces.len()]`.
    fn bench_throughput(
        plat: &Arc<SeccompTrapPlatform>,
        spaces: &[SpaceId],
        n: usize,
    ) -> (f64, u64) {
        let barrier = Arc::new(Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let plat = Arc::clone(plat);
                let barrier = Arc::clone(&barrier);
                let space = spaces[i % spaces.len()];
                let vcpu = new_vcpu(plat.as_ref());
                std::thread::spawn(move || {
                    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                    for _ in 0..TRAP_WARMUP {
                        plat.run(vcpu, space, &mut regs).expect("warmup run");
                    }
                    barrier.wait();
                    let t0 = Instant::now();
                    let mut traps = 0u64;
                    while t0.elapsed() < THROUGHPUT_WINDOW {
                        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                        traps += 1;
                    }
                    let elapsed = t0.elapsed();
                    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
                    (traps, elapsed)
                })
            })
            .collect();
        let mut total = 0u64;
        let mut longest = Duration::ZERO;
        for h in handles {
            let (traps, elapsed) = h.join().expect("worker join");
            total += traps;
            longest = longest.max(elapsed);
        }
        (total as f64 / longest.as_secs_f64(), total)
    }

    fn print_mm(label: &str, m: &Stats, p: &Stats, u: &Stats) {
        println!(
            "{label:<44} | map p50={:8.2} us p99={:8.2} | protect p50={:8.2} us p99={:8.2} | unmap p50={:8.2} us p99={:8.2} | n={}",
            m.p50_us, m.p99_us, p.p50_us, p.p99_us, u.p50_us, u.p99_us, m.n
        );
    }

    /// Patching off, then on, in one process (`RVISOR_SYSTRAP_PATCH` is ignored here).
    pub fn run() {
        for threshold in [0, SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD] {
            run_with(threshold);
        }
    }

    fn run_with(patch_threshold: u32) {
        let host = LinuxHost::new();
        let config = SeccompTrapConfig::default().with_patch_threshold(patch_threshold);
        let plat = Arc::new(SeccompTrapPlatform::with_config(config).expect("SeccompTrapPlatform"));
        let code = host.alloc_backing(2 * PAGE as usize).expect("alloc code");
        let data = host.alloc_backing(PAGE as usize).expect("alloc data");
        // SAFETY: `code.base` points to two freshly allocated writable pages.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GETPID_LOOP.as_ptr(),
                code.base as *mut u8,
                GETPID_LOOP.len(),
            );
            core::ptr::copy_nonoverlapping(
                SPIN_LOOP.as_ptr(),
                (code.base + PAGE as usize) as *mut u8,
                SPIN_LOOP.len(),
            );
        }
        let space = plat.new_address_space().expect("new_address_space");
        let rx = Prot::READ.union(Prot::EXEC);
        map_page(plat.as_ref(), space, CODE_VA, code.id, 0, rx);
        map_page(plat.as_ref(), space, SPIN_VA, code.id, PAGE, rx);

        let mode = if patch_threshold == 0 { "off" } else { "on" };
        println!(
            "=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching {mode} ==="
        );
        let g = bench_getpid(plat.as_ref(), space);
        println!(
            "{:<44} | p50={:8.2} us | p99={:8.2} us | mean={:8.2} us | n={}",
            "single-vCPU getpid trap", g.p50_us, g.p99_us, g.mean_us, g.n
        );

        let (m, p, u) = bench_mm(plat.as_ref(), space, data.id, MM_WARMUP, MM_ITERS, None);
        print_mm("4 KiB mm ops, no vCPU running", &m, &p, &u);

        let (m, p, u, traps) = bench_mm_while_spinning(&plat, space, data.id);
        print_mm("4 KiB mm ops, another vCPU spinning", &m, &p, &u);
        println!("{:<44} | spinner traps during window = {traps}", "");

        // N spaces with one vCPU each share nothing in the stub: the host's scaling ceiling.
        let mut spaces = vec![space];
        while spaces.len() < THROUGHPUT_VCPUS[THROUGHPUT_VCPUS.len() - 1] {
            let s = plat.new_address_space().expect("new_address_space");
            map_page(plat.as_ref(), s, CODE_VA, code.id, 0, rx);
            spaces.push(s);
        }
        for (label, many) in [("one space", false), ("one space each", true)] {
            for n in THROUGHPUT_VCPUS {
                let set = if many { &spaces[..n] } else { &spaces[..1] };
                let (rate, total) = bench_throughput(&plat, set, n);
                println!(
                    "{:<44} | aggregate={:8.3} Mtraps/s | per-vCPU={:8.3} Mtraps/s | traps={total}",
                    format!("{n}-vCPU getpid throughput ({label})"),
                    rate / 1e6,
                    rate / 1e6 / n as f64,
                );
            }
        }
        if let Some(st) = plat.debug_usertrap_stats(space) {
            println!(
                "{:<44} | patched sites={} sigsys exits={} patched exits={}",
                "usertrap counters (first space)",
                st.patched_sites,
                st.sigsys_exits,
                st.patched_exits
            );
        }
        for &s in &spaces[1..] {
            plat.destroy_address_space(s)
                .expect("destroy_address_space");
        }

        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(code.id).expect("release code");
        host.release_region(data.id).expect("release data");
    }
}
