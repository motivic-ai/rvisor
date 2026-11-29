//! Arm64 `SeccompTrapPlatform` syscall trap cost with 1, 2, 4 and 8 concurrent vCPUs,
//! all in ONE address space versus one address space each, for both spin configs.
//!
//! Every vCPU runs on its own host thread executing `mov x8, #172; svc #0; b .-8`, so
//! each `Platform::run` is one full trap round trip. Rounds interleave all cases so
//! host noise spreads across them.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench systrap_smp`

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn main() {
    eprintln!("systrap_smp benchmark requires Linux aarch64");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    arm64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_bench {
    use std::sync::{Arc, Barrier};
    use std::time::Instant;

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::Arm64;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, SpaceId, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};

    const PAGE: u64 = 4096;
    const CODE_VA: u64 = 0x0040_0000;
    const STACK_VA: u64 = 0x0041_0000;
    const VCPU_COUNTS: [usize; 4] = [1, 2, 4, 8];
    const MAX_VCPUS: usize = 8;
    const WARMUP: usize = 1_000;
    const TRAPS: usize = 20_000;
    const ROUNDS: usize = 5;
    const GUEST_GETPID_LOOP: [u32; 3] = [0xD280_1588, 0xD400_0001, 0x17FF_FFFE];

    struct Setup {
        plat: Arc<SeccompTrapPlatform>,
        shared: SpaceId,
        separate: Vec<SpaceId>,
        shared_vcpus: Vec<VcpuId>,
        separate_vcpus: Vec<VcpuId>,
    }

    fn setup(config: SeccompTrapConfig, host: &LinuxHost) -> Setup {
        let plat = Arc::new(
            SeccompTrapPlatform::with_registry_and_config(host.registry(), config)
                .expect("SeccompTrapPlatform"),
        );
        let mem = host
            .alloc_backing(2 * PAGE as usize)
            .expect("alloc_backing");
        // SAFETY: `mem.base` points to two writable pages owned by `host`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GUEST_GETPID_LOOP.as_ptr(),
                mem.base as *mut u32,
                GUEST_GETPID_LOOP.len(),
            );
        }
        let new_space = || {
            let s = plat.new_address_space().expect("new_address_space");
            for (va, off, prot) in [
                (CODE_VA, 0, Prot::READ.union(Prot::EXEC)),
                (STACK_VA, PAGE, Prot::READ.union(Prot::WRITE)),
            ] {
                plat.map(
                    s,
                    GuestRange::new(va, PAGE),
                    MapSource::Extents(ExtentRun {
                        region: mem.id,
                        offset: off,
                        len: PAGE,
                    }),
                    prot,
                )
                .expect("map");
            }
            s
        };
        let new_vcpu = || plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let shared = new_space();
        let separate = (0..MAX_VCPUS).map(|_| new_space()).collect();
        let shared_vcpus = (0..MAX_VCPUS).map(|_| new_vcpu()).collect();
        let separate_vcpus = (0..MAX_VCPUS).map(|_| new_vcpu()).collect();
        Setup {
            plat,
            shared,
            separate,
            shared_vcpus,
            separate_vcpus,
        }
    }

    /// Run `n` vCPUs concurrently; returns (mean ns per trap per vCPU, aggregate Mtraps/s).
    fn measure(s: &Setup, n: usize, same_space: bool) -> (f64, f64) {
        let barrier = Arc::new(Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let plat = Arc::clone(&s.plat);
                let barrier = Arc::clone(&barrier);
                let (space, vcpu) = if same_space {
                    (s.shared, s.shared_vcpus[i])
                } else {
                    (s.separate[i], s.separate_vcpus[i])
                };
                std::thread::spawn(move || {
                    let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE);
                    let trap = |regs: &mut _| {
                        assert_eq!(plat.run(vcpu, space, regs), Ok(Exit::Syscall));
                    };
                    for _ in 0..WARMUP {
                        trap(&mut regs);
                    }
                    barrier.wait();
                    let t0 = Instant::now();
                    for _ in 0..TRAPS {
                        trap(&mut regs);
                    }
                    t0.elapsed().as_nanos() as f64
                })
            })
            .collect();
        let elapsed: Vec<f64> = handles
            .into_iter()
            .map(|h| h.join().expect("vCPU thread"))
            .collect();
        let mean_ns = elapsed.iter().sum::<f64>() / (n * TRAPS) as f64;
        let wall_ns = elapsed.iter().copied().fold(0.0, f64::max);
        (mean_ns, (n * TRAPS) as f64 * 1e3 / wall_ns)
    }

    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    pub fn run() {
        let host = LinuxHost::new();
        let configs = [
            ("spin_ns=50us", SeccompTrapConfig::default()),
            ("spin_ns=0", SeccompTrapConfig::pure_futex()),
        ];
        let setups: Vec<Setup> = configs.iter().map(|&(_, c)| setup(c, &host)).collect();
        let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
        println!(
            "systrap_smp: {TRAPS} SYS_getpid traps per vCPU after {WARMUP} warmup, \
             {ROUNDS} interleaved rounds, {cpus} host CPUs"
        );

        // samples[config][count][mode] = Vec<(ns/trap, Mtraps/s)>
        let mut samples = vec![vec![[Vec::new(), Vec::new()]; VCPU_COUNTS.len()]; configs.len()];
        for round in 1..=ROUNDS {
            for (ci, s) in setups.iter().enumerate() {
                for (ni, &n) in VCPU_COUNTS.iter().enumerate() {
                    for (mi, same) in [true, false].into_iter().enumerate() {
                        let (ns, mtps) = measure(s, n, same);
                        println!(
                            "round={round} config={} vcpus={n} mode={} ns_per_trap={ns:.1} \
                             aggregate_mtraps_s={mtps:.3}",
                            configs[ci].0,
                            if same {
                                "same_space"
                            } else {
                                "separate_spaces"
                            },
                        );
                        samples[ci][ni][mi].push((ns, mtps));
                    }
                }
            }
        }

        println!();
        println!(
            "| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |"
        );
        println!("|---|---|---|---|---|");
        for (ci, per_count) in samples.iter().enumerate() {
            for (ni, per_mode) in per_count.iter().enumerate() {
                for (mi, v) in per_mode.iter().enumerate() {
                    let mut ns: Vec<f64> = v.iter().map(|x| x.0).collect();
                    let mut mt: Vec<f64> = v.iter().map(|x| x.1).collect();
                    let (ns_lo, ns_hi) = (
                        ns.iter().copied().fold(f64::MAX, f64::min),
                        ns.iter().copied().fold(0.0, f64::max),
                    );
                    let (mt_lo, mt_hi) = (
                        mt.iter().copied().fold(f64::MAX, f64::min),
                        mt.iter().copied().fold(0.0, f64::max),
                    );
                    println!(
                        "| {} | {} | {} | {:.0} ({ns_lo:.0}-{ns_hi:.0}) | {:.3} ({mt_lo:.3}-{mt_hi:.3}) |",
                        configs[ci].0,
                        VCPU_COUNTS[ni],
                        if mi == 0 {
                            "same space"
                        } else {
                            "separate spaces"
                        },
                        median(&mut ns),
                        median(&mut mt),
                    );
                }
            }
        }

        for s in setups {
            for v in s.shared_vcpus.iter().chain(&s.separate_vcpus) {
                s.plat.destroy_vcpu(*v).expect("destroy_vcpu");
            }
            for sp in std::iter::once(s.shared).chain(s.separate) {
                s.plat
                    .destroy_address_space(sp)
                    .expect("destroy_address_space");
            }
        }
    }
}
