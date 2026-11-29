//! Head-to-head Linux x86-64 platform trap-cost and MM-operation benchmark.
//!
//! Compares in one optimized invocation on the same host:
//! 1. Native Linux raw `SYS_getpid` (`syscall` instruction).
//! 2. [`PtracePlatform`] (`PTRACE_SYSEMU`).
//! 3. [`SeccompTrapPlatform`] pure-futex (`spin_ns = 0`).
//! 4. [`SeccompTrapPlatform`] default spin-then-futex (`spin_ns = 50_000`).
//! 5. [`KvmPlatform`] (`LSTAR` + `KVM_SYNC_X86_REGS`), skipped cleanly if `/dev/kvm` is absent.
//!
//! Also measures `Platform::map`, `Platform::protect`, and `Platform::unmap` (4 KiB)
//! across every available backend.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench trap_cost`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("trap_cost benchmark currently requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_bench {
    use core::arch::asm;
    use std::hint::black_box;
    use std::time::Instant;

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{CpuFeatures, X86_64};
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, VcpuConfig,
        VcpuId,
    };
    use rvisor_kernel_platform::{
        KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
    };

    const PAGE: usize = 4096;
    const PAGE_U64: u64 = 4096;
    const SYS_GETPID: u64 = 39;

    const NATIVE_ITERS: usize = 100_000;
    const TRAP_WARMUP: usize = 500;
    const TRAP_ITERS: usize = 10_000;
    const MM_WARMUP: usize = 50;
    const MM_ITERS: usize = 500;

    /// Guest x86-64 machine code loop:
    /// ```asm
    /// .loop:
    ///     mov eax, 39     ; b8 27 00 00 00  (SYS_getpid)
    ///     syscall         ; 0f 05
    ///     jmp .loop       ; eb f7           (rel8 = -9)
    /// ```
    const GUEST_GETPID_LOOP: [u8; 9] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7];

    #[inline(always)]
    fn native_sys_getpid() -> i64 {
        let ret: i64;
        // SAFETY: `SYS_getpid` (39) is a read-only Linux syscall with no memory side effects.
        unsafe {
            asm!(
                "syscall",
                inlateout("rax") SYS_GETPID as i64 => ret,
                out("rcx") _,
                out("r11") _,
                options(nostack, preserves_flags)
            );
        }
        ret
    }

    struct Stats {
        mean_ns: f64,
        p50_ns: f64,
        p95_ns: f64,
        p99_ns: f64,
    }

    fn summarize(samples_ns: &mut [u64]) -> Stats {
        samples_ns.sort_unstable();
        let n = samples_ns.len();
        let sum: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
        let mean_ns = (sum as f64) / (n as f64);
        let p50_ns = samples_ns[n / 2] as f64;
        let p95_ns = samples_ns[(n * 95) / 100] as f64;
        let p99_ns = samples_ns[(n * 99) / 100] as f64;
        Stats {
            mean_ns,
            p50_ns,
            p95_ns,
            p99_ns,
        }
    }

    fn bench_native_getpid() -> f64 {
        for _ in 0..10_000 {
            black_box(native_sys_getpid());
        }
        let t0 = Instant::now();
        for _ in 0..NATIVE_ITERS {
            black_box(native_sys_getpid());
        }
        let elapsed = t0.elapsed().as_nanos() as f64;
        elapsed / (NATIVE_ITERS as f64)
    }

    fn bench_platform_traps(
        name: &str,
        host: &LinuxHost,
        platform: &dyn Platform,
        vcpu_id: u32,
    ) -> Stats {
        let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
        // SAFETY: `code_reg.base` points to `PAGE` freshly allocated writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GUEST_GETPID_LOOP.as_ptr(),
                code_reg.base as *mut u8,
                GUEST_GETPID_LOOP.len(),
            );
        }

        let space = platform.new_address_space().expect("new_address_space");
        let code_va = 0x0000_0000_0040_0000u64;
        platform
            .map(
                space,
                GuestRange::new(code_va, PAGE_U64),
                MapSource::Extents(ExtentRun {
                    region: code_reg.id,
                    offset: 0,
                    len: PAGE_U64,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map guest code");

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(vcpu_id),
                cpu_features: CpuFeatures::default(),
            })
            .expect("new_vcpu");

        let mut regs = X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);

        for _ in 0..TRAP_WARMUP {
            let exit = platform.run(vcpu, space, &mut regs).expect("warmup run");
            assert_eq!(exit, Exit::Syscall, "{name}: expected Exit::Syscall");
            assert_eq!(regs.orig_rax, SYS_GETPID, "{name}: expected SYS_getpid");
            regs.rax = 1234;
        }

        let mut samples = Vec::with_capacity(TRAP_ITERS);
        for _ in 0..TRAP_ITERS {
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("measured run");
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(exit, Exit::Syscall, "{name}: expected Exit::Syscall");
            assert_eq!(regs.orig_rax, SYS_GETPID, "{name}: expected SYS_getpid");
            regs.rax = 1234;
            samples.push(dt);
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(code_reg.id).expect("release code");

        summarize(&mut samples)
    }

    fn bench_platform_mm(host: &LinuxHost, platform: &dyn Platform) -> (Stats, Stats, Stats) {
        let data_reg = host.alloc_backing(PAGE).expect("alloc data backing");
        let space = platform.new_address_space().expect("new_address_space");
        let target_va = 0x0000_0000_0060_0000u64;
        let range = GuestRange::new(target_va, PAGE_U64);
        let src = MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: PAGE_U64,
        });

        for _ in 0..MM_WARMUP {
            platform
                .map(space, range, src, Prot::READ.union(Prot::WRITE))
                .expect("warmup map");
            platform
                .protect(space, range, Prot::READ)
                .expect("warmup protect");
            platform.unmap(space, range).expect("warmup unmap");
        }

        let mut map_samples = Vec::with_capacity(MM_ITERS);
        let mut prot_samples = Vec::with_capacity(MM_ITERS);
        let mut unmap_samples = Vec::with_capacity(MM_ITERS);

        for _ in 0..MM_ITERS {
            let t0 = Instant::now();
            platform
                .map(space, range, src, Prot::READ.union(Prot::WRITE))
                .expect("map");
            map_samples.push(t0.elapsed().as_nanos() as u64);

            let t1 = Instant::now();
            platform.protect(space, range, Prot::READ).expect("protect");
            prot_samples.push(t1.elapsed().as_nanos() as u64);

            let t2 = Instant::now();
            platform.unmap(space, range).expect("unmap");
            unmap_samples.push(t2.elapsed().as_nanos() as u64);
        }

        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(data_reg.id).expect("release data");

        (
            summarize(&mut map_samples),
            summarize(&mut prot_samples),
            summarize(&mut unmap_samples),
        )
    }

    fn print_trap_row(label: &str, s: &Stats) {
        println!(
            "{label:<36} | mean={:8.2} us | p50={:8.2} us | p95={:8.2} us | p99={:8.2} us",
            s.mean_ns / 1_000.0,
            s.p50_ns / 1_000.0,
            s.p95_ns / 1_000.0,
            s.p99_ns / 1_000.0,
        );
    }

    fn print_mm_row(label: &str, map: &Stats, prot: &Stats, unmap: &Stats) {
        println!(
            "{label:<36} | map p50={:7.2} us (mean {:7.2}) | protect p50={:7.2} us (mean {:7.2}) | unmap p50={:7.2} us (mean {:7.2})",
            map.p50_ns / 1_000.0,
            map.mean_ns / 1_000.0,
            prot.p50_ns / 1_000.0,
            prot.mean_ns / 1_000.0,
            unmap.p50_ns / 1_000.0,
            unmap.mean_ns / 1_000.0,
        );
    }

    pub fn run() {
        let host = LinuxHost::new();

        println!(
            "=== x86-64 Syscall Trap Cost (SYS_getpid, warmup={TRAP_WARMUP}, n={TRAP_ITERS}) ==="
        );
        let native_ns = bench_native_getpid();
        println!(
            "{:<36} | mean={:8.3} us ({:.1} ns/call, n={NATIVE_ITERS})",
            "native Linux SYS_getpid",
            native_ns / 1_000.0,
            native_ns,
        );

        let ptrace = PtracePlatform::new().expect("PtracePlatform::new");
        let ptrace_traps = bench_platform_traps("ptrace", &host, &ptrace, 1);
        print_trap_row("PtracePlatform (PTRACE_SYSEMU)", &ptrace_traps);

        let systrap_futex = SeccompTrapPlatform::with_config(SeccompTrapConfig::pure_futex())
            .expect("SeccompTrapPlatform pure_futex");
        let st_futex_traps = bench_platform_traps("systrap-futex", &host, &systrap_futex, 2);
        print_trap_row("SeccompTrapPlatform (spin_ns=0)", &st_futex_traps);

        let systrap_spin = SeccompTrapPlatform::new().expect("SeccompTrapPlatform default");
        let st_spin_traps = bench_platform_traps("systrap-spin", &host, &systrap_spin, 3);
        print_trap_row("SeccompTrapPlatform (spin_ns=50us)", &st_spin_traps);

        let kvm_opt = match KvmPlatform::new() {
            Ok(k) => Some(k),
            Err(PlatformError::Unsupported) => None,
            Err(e) => panic!("unexpected KvmPlatform::new error: {e:?}"),
        };
        if let Some(ref kvm) = kvm_opt {
            let kvm_traps = bench_platform_traps("kvm", &host, kvm, 4);
            print_trap_row("KvmPlatform (LSTAR+SYNC_REGS)", &kvm_traps);
        } else {
            println!("{:<36} | skipped (/dev/kvm unavailable)", "KvmPlatform");
        }

        println!();
        println!("=== x86-64 Platform MM Operations (4 KiB, warmup={MM_WARMUP}, n={MM_ITERS}) ===");
        let (pm, pp, pu) = bench_platform_mm(&host, &ptrace);
        print_mm_row("PtracePlatform", &pm, &pp, &pu);

        let (sfm, sfp, sfu) = bench_platform_mm(&host, &systrap_futex);
        print_mm_row("SeccompTrapPlatform (spin_ns=0)", &sfm, &sfp, &sfu);

        let (ssm, ssp, ssu) = bench_platform_mm(&host, &systrap_spin);
        print_mm_row("SeccompTrapPlatform (spin_ns=50us)", &ssm, &ssp, &ssu);

        if let Some(ref kvm) = kvm_opt {
            let (km, kp, ku) = bench_platform_mm(&host, kvm);
            print_mm_row("KvmPlatform", &km, &kp, &ku);
        } else {
            println!("{:<36} | skipped (/dev/kvm unavailable)", "KvmPlatform");
        }
    }
}
