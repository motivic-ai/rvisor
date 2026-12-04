//! Head-to-head benchmark for x86-64 Linux vDSO (`__vdso_clock_gettime`) vs
//! `ptrace` `syscall` trap vs native Linux `clock_gettime` (libc/vDSO and raw syscall).
//!
//! Run in an optimized build on Linux x86-64 with:
//! `cargo bench -p rvisor-kernel-platform --bench vdso_x86_64`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("vdso_x86_64 benchmark requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_bench {
    use std::time::Instant;

    use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, Timespec};
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::syscall::{SYS_CLOCK_GETTIME, SYS_GETPID};
    use rvisor_kernel_arch::x86_64::{CpuFeatures, X86_64};
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::vdso::lookup_vdso_symbol;
    use rvisor_kernel_platform::vdso::x86_64::{
        SYM_VDSO_CLOCK_GETTIME, build_x86_64_vdso_image, calibrate_tsc_freq_hz, has_invariant_tsc,
        install_x86_64_vdso,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    // Tight benchmark loop calling `r12` (`__vdso_clock_gettime(CLOCK_MONOTONIC, r13)`) `rbx` times.
    #[rustfmt::skip]
    const HARNESS_BENCH_VDSO_LOOP: &[u8] = &[
        0xBF, 0x01, 0x00, 0x00, 0x00, // mov  edi, 1
        0x4C, 0x89, 0xEE,             // mov  rsi, r13
        0x41, 0xFF, 0xD4,             // call r12
        0x48, 0xFF, 0xCB,             // dec  rbx
        0x75, 0xF0,                   // jne  .Lbloop
        0xB8, 0x27, 0x00, 0x00, 0x00, // mov  eax, 39
        0x0F, 0x05,                   // syscall
    ];

    // Tight trapping loop: `mov eax, 228 (SYS_clock_gettime); syscall; jmp -9`
    const HARNESS_BENCH_TRAP_LOOP: &[u8] = &[0xB8, 0xE4, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xEB, 0xF7];

    fn map_code(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        bytes: &[u8],
    ) -> HostRegion {
        assert!(bytes.len() <= 4096);
        let region = host.alloc_backing(4096).expect("alloc code");
        // SAFETY: `region.base` points to 4096 writable bytes in the warden.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), region.base as *mut u8, bytes.len());
        }
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
        region
    }

    fn map_page(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        prot: Prot,
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc page");
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                prot,
            )
            .expect("map page");
        region
    }

    pub fn run() {
        unsafe extern "C" {
            fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
        }

        let host = LinuxHost::new();
        assert!(has_invariant_tsc());
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(699),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.release` after dropping `space`.
        let vdso =
            unsafe { install_x86_64_vdso(&host, &platform, space) }.expect("install_x86_64_vdso");
        let img = build_x86_64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETTIME).unwrap();

        let vdso_code_addr = 0x0000_0000_0060_0000u64;
        let trap_code_addr = 0x0000_0000_0061_0000u64;
        let data_addr = 0x0000_0000_0062_0000u64;
        let stack_addr = 0x0000_0000_0063_0000u64;
        let vdso_code = map_code(
            &host,
            &platform,
            space,
            vdso_code_addr,
            HARNESS_BENCH_VDSO_LOOP,
        );
        let trap_code = map_code(
            &host,
            &platform,
            space,
            trap_code_addr,
            HARNESS_BENCH_TRAP_LOOP,
        );
        let data = map_page(
            &host,
            &platform,
            space,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        );
        let stack = map_page(
            &host,
            &platform,
            space,
            stack_addr,
            Prot::READ.union(Prot::WRITE),
        );

        // Warm up runner thread & vDSO caches.
        {
            let mut regs = X86_64::init_user_regs(vdso_code_addr, stack_addr + 4096);
            regs.r12 = gettime_addr;
            regs.r13 = data_addr;
            regs.rbx = 1_000;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }

        // 1. Guest `__vdso_clock_gettime(CLOCK_MONOTONIC)` via x86-64 vDSO (100,000 calls x 5 runs).
        const VDSO_CALLS: u64 = 100_000;
        const ROUNDS: usize = 5;
        let mut vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut regs = X86_64::init_user_regs(vdso_code_addr, stack_addr + 4096);
            regs.r12 = gettime_addr;
            regs.r13 = data_addr;
            regs.rbx = VDSO_CALLS;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("vdso run");
            let dt = t0.elapsed();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.rbx, 0);
            vdso_ns_per_call.push(dt.as_nanos() as f64 / VDSO_CALLS as f64);
        }

        // 2. Guest trapping `syscall` `SYS_CLOCK_GETTIME` inside PtracePlatform (2,000 calls).
        const TRAP_CALLS: usize = 2_000;
        let mut trap_samples_ns = Vec::with_capacity(TRAP_CALLS);
        let mut trap_regs = X86_64::init_user_regs(trap_code_addr, stack_addr + 4096);
        trap_regs.rsi = data_addr;
        for _ in 0..TRAP_CALLS {
            trap_regs.rdi = CLOCK_MONOTONIC as u64;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut trap_regs).expect("trap run");
            debug_assert_eq!(exit, Exit::Syscall);
            debug_assert_eq!(trap_regs.orig_rax, SYS_CLOCK_GETTIME);
            debug_assert_eq!(trap_regs.rdi, CLOCK_MONOTONIC as u64);
            let now_ns = host.monotonic_nanos();
            let ts = Timespec::from_nanos(now_ns);
            // SAFETY: `data.base` is mapped RW in the warden.
            unsafe {
                (data.base as *mut Timespec).write_volatile(ts);
            }
            trap_regs.rax = 0;
            trap_samples_ns.push(t0.elapsed().as_nanos() as u64);
        }

        // 3. Native Linux `clock_gettime(CLOCK_MONOTONIC)` via libc/kernel vDSO (100,000 calls x 5 runs).
        const NATIVE_CALLS: usize = 100_000;
        let mut native_vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut ts = Timespec::default();
            let t0 = Instant::now();
            for _ in 0..NATIVE_CALLS {
                // SAFETY: `&mut ts` is a valid aligned `Timespec`.
                let rc = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
                std::hint::black_box(rc);
                std::hint::black_box(&ts);
            }
            let dt = t0.elapsed();
            native_vdso_ns_per_call.push(dt.as_nanos() as f64 / NATIVE_CALLS as f64);
        }

        // 4. Native Linux raw `SYS_clock_gettime` syscall via `LinuxHost::monotonic_nanos`.
        let mut native_syscall_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let t0 = Instant::now();
            for _ in 0..NATIVE_CALLS {
                let ns = host.monotonic_nanos();
                std::hint::black_box(ns);
            }
            let dt = t0.elapsed();
            native_syscall_ns_per_call.push(dt.as_nanos() as f64 / NATIVE_CALLS as f64);
        }

        let summary_f64 = |mut v: Vec<f64>| -> (f64, f64, f64) {
            v.sort_by(|a, b| a.total_cmp(b));
            let avg = v.iter().sum::<f64>() / v.len() as f64;
            (avg, v[0], v[v.len() - 1])
        };

        let (vdso_avg, vdso_min, vdso_max) = summary_f64(vdso_ns_per_call);
        let (nat_v_avg, nat_v_min, nat_v_max) = summary_f64(native_vdso_ns_per_call);
        let (nat_s_avg, nat_s_min, nat_s_max) = summary_f64(native_syscall_ns_per_call);

        trap_samples_ns.sort_unstable();
        let trap_avg_ns = trap_samples_ns.iter().sum::<u64>() as f64 / trap_samples_ns.len() as f64;
        let trap_p50_ns = trap_samples_ns[trap_samples_ns.len() / 2] as f64;
        let trap_p95_ns = trap_samples_ns[(trap_samples_ns.len() * 95) / 100] as f64;

        let speedup_vs_ptrace = trap_avg_ns / vdso_avg;
        let tsc_hz = calibrate_tsc_freq_hz(&host).unwrap();

        println!("=== K5 x86-64 Linux vDSO Head-to-Head Benchmark (TSC={tsc_hz} Hz) ===");
        println!(
            "Guest rvisor x86-64 vDSO (100,000 calls x {ROUNDS}, 0 traps): avg={vdso_avg:.2} ns/call (min={vdso_min:.2}, max={vdso_max:.2})"
        );
        println!(
            "Guest ptrace syscall trap (2,000 calls):                      avg={:.2} us/call ({trap_avg_ns:.0} ns, p50={:.2} us, p95={:.2} us)",
            trap_avg_ns / 1_000.0,
            trap_p50_ns / 1_000.0,
            trap_p95_ns / 1_000.0
        );
        println!(
            "Native Linux clock_gettime (libc/vDSO, 100,000 x {ROUNDS}):   avg={nat_v_avg:.2} ns/call (min={nat_v_min:.2}, max={nat_v_max:.2})"
        );
        println!(
            "Native Linux clock_gettime (raw syscall, 100,000 x {ROUNDS}): avg={nat_s_avg:.2} ns/call (min={nat_s_min:.2}, max={nat_s_max:.2})"
        );
        println!("Speedup (rvisor x86-64 vDSO vs ptrace syscall): {speedup_vs_ptrace:.1}x");

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(stack.id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(trap_code.id).unwrap();
        host.release_region(vdso_code.id).unwrap();
    }
}
