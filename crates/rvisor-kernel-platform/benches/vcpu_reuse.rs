//! Benchmark comparing `destroy_vcpu` + `new_vcpu` against `reset_vcpu`,
//! each followed by one `run` to the guest's first syscall, alternating.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench vcpu_reuse < /dev/null`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("vcpu_reuse benchmark requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_bench {
    use std::fs;
    use std::time::Instant;

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{CpuFeatures, PAGE_SIZE, X86_64, syscall};
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, VcpuConfig,
        VcpuId,
    };
    use rvisor_kernel_platform::{KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform};

    const CODE_VA: u64 = 0x0000_0000_0040_0000;
    const STACK_TOP: u64 = 0x0000_0000_0050_0000;
    const WARMUP: usize = 20;
    const REPS: usize = 300;

    /// `mov eax, 39 (SYS_getpid); syscall`
    const GUEST_GETPID: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];

    struct Summary {
        median_us: f64,
        min_us: f64,
        max_us: f64,
    }

    fn summarize(samples_ns: &mut [u64]) -> Summary {
        samples_ns.sort_unstable();
        let n = samples_ns.len();
        let median_ns = if n % 2 == 1 {
            samples_ns[n / 2] as f64
        } else {
            (samples_ns[n / 2 - 1] as f64 + samples_ns[n / 2] as f64) / 2.0
        };
        Summary {
            median_us: median_ns / 1_000.0,
            min_us: samples_ns[0] as f64 / 1_000.0,
            max_us: samples_ns[n - 1] as f64 / 1_000.0,
        }
    }

    fn print_summary(label: &str, s: &Summary) {
        println!(
            "  {label:<28} | median={:8.2} us | min..max={:7.2}..{:8.2} us",
            s.median_us, s.min_us, s.max_us,
        );
    }

    fn bench_backend(name: &str, host: &LinuxHost, plat: &dyn Platform, cfg: &VcpuConfig) {
        let code_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc code backing");
        // SAFETY: `code_reg.base` points to `PAGE_SIZE` freshly allocated writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GUEST_GETPID.as_ptr(),
                code_reg.base as *mut u8,
                GUEST_GETPID.len(),
            );
        }

        let spaces = [
            plat.new_address_space().expect("space 0"),
            plat.new_address_space().expect("space 1"),
        ];
        for space in spaces {
            plat.map(
                space,
                GuestRange::new(CODE_VA, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: code_reg.id,
                    offset: 0,
                    len: PAGE_SIZE,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
        }

        let mut vcpu = plat.new_vcpu(cfg).expect("initial new_vcpu");
        let supports_reset = match plat.reset_vcpu(vcpu) {
            Ok(()) => true,
            Err(PlatformError::Unsupported) => false,
            Err(e) => panic!("{name}: unexpected reset_vcpu error: {e:?}"),
        };

        // Prime both spaces once.
        for space in spaces {
            let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        }

        let mut destroy_new_ns = Vec::with_capacity(REPS);
        let mut reset_ns = Vec::with_capacity(REPS);

        for iter in 0..(WARMUP + REPS) {
            let measure = iter >= WARMUP;
            let space_a = spaces[iter & 1];
            let space_b = spaces[(iter & 1) ^ 1];

            // Destroy + new_vcpu + run to first syscall.
            let t0 = Instant::now();
            plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
            vcpu = plat.new_vcpu(cfg).expect("new_vcpu");
            let mut regs_dn = X86_64::init_user_regs(CODE_VA, STACK_TOP);
            let exit_dn = plat
                .run(vcpu, space_a, &mut regs_dn)
                .expect("run after new");
            let dt_dn = t0.elapsed().as_nanos() as u64;
            assert_eq!(exit_dn, Exit::Syscall);
            assert_eq!(regs_dn.orig_rax, syscall::SYS_GETPID);
            if measure {
                destroy_new_ns.push(dt_dn);
            }

            if supports_reset {
                // reset_vcpu + run to first syscall.
                let t1 = Instant::now();
                plat.reset_vcpu(vcpu).expect("reset_vcpu");
                let mut regs_rs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                let exit_rs = plat
                    .run(vcpu, space_b, &mut regs_rs)
                    .expect("run after reset");
                let dt_rs = t1.elapsed().as_nanos() as u64;
                assert_eq!(exit_rs, Exit::Syscall);
                assert_eq!(regs_rs.orig_rax, syscall::SYS_GETPID);
                if measure {
                    reset_ns.push(dt_rs);
                }
            }
        }

        println!("[{name}] (warmup={WARMUP}, n={REPS}, alternating spaces)");
        let dn = summarize(&mut destroy_new_ns);
        print_summary("destroy_vcpu+new_vcpu+run", &dn);
        if supports_reset {
            let rs = summarize(&mut reset_ns);
            print_summary("reset_vcpu+run", &rs);
            let saved = dn.median_us - rs.median_us;
            let ratio = dn.median_us / rs.median_us.max(0.001);
            println!(
                "  savings                      | {:+.2} us/iter ({:.2}x faster median)",
                saved, ratio
            );
        } else {
            println!("  reset_vcpu+run               | Unsupported (default)");
        }

        plat.destroy_vcpu(vcpu).expect("final destroy_vcpu");
        for space in spaces {
            plat.destroy_address_space(space)
                .expect("destroy_address_space");
        }
        host.release_region(code_reg.id).expect("release code");
    }

    pub fn run() {
        let loadavg = fs::read_to_string("/proc/loadavg")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unavailable".to_string());
        println!("=== x86-64 vCPU Reuse Cost (loadavg: {loadavg}) ===");

        let host = LinuxHost::new();
        let default_cfg = VcpuConfig {
            id: VcpuId(1),
            cpu_features: CpuFeatures::default(),
        };

        match KvmPlatform::with_registry(host.registry()) {
            Ok(kvm) => {
                let kvm_cfg = VcpuConfig {
                    id: VcpuId(1),
                    cpu_features: kvm.host_cpu_features(),
                };
                bench_backend("KvmPlatform", &host, &kvm, &kvm_cfg);
            }
            Err(PlatformError::Unsupported) => {
                println!("[KvmPlatform] skipped (/dev/kvm unavailable)");
            }
            Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
        }

        let systrap = SeccompTrapPlatform::with_registry(host.registry())
            .expect("SeccompTrapPlatform::with_registry");
        bench_backend("SeccompTrapPlatform", &host, &systrap, &default_cfg);

        let ptrace =
            PtracePlatform::with_registry(host.registry()).expect("PtracePlatform::with_registry");
        bench_backend("PtracePlatform", &host, &ptrace, &default_cfg);
    }
}
