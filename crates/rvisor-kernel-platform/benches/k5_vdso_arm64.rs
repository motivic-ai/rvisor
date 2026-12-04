//! Head-to-head arm64 Linux vDSO vs `ptrace` `svc #0` vs native Linux `clock_gettime` benchmark.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench k5_vdso_arm64`

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn main() {
    eprintln!("k5_vdso_arm64 benchmark requires Linux aarch64");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    arm64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_bench {
    use std::time::Instant;

    use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, Timespec};
    use rvisor_kernel_arch::arm64::syscall::{SYS_CLOCK_GETTIME, SYS_GETPID};
    use rvisor_kernel_arch::{CpuFeatures, Regs};
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::vdso::arm64::{
        SYM_CLOCK_GETTIME, build_arm64_vdso_image, install_arm64_vdso, read_cntfrq_el0,
    };
    use rvisor_kernel_platform::vdso::lookup_vdso_symbol;
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    // Verified AArch64 guest harness sequences (assembled via GNU `as` + `objdump -d -r`, 0 relocs).
    const HARNESS_BENCH_VDSO_LOOP: [u32; 7] = [
        0x5280_0020, // mov  w0, #1 (CLOCK_MONOTONIC)
        0xAA14_03E1, // mov  x1, x20
        0xD63F_0260, // blr  x19
        0xF100_06B5, // subs x21, x21, #1
        0x54FF_FF81, // b.ne .Lbench_vdso_loop
        0xD280_1588, // mov  x8, #172 (sentinel)
        0xD400_0001, // svc  #0
    ];

    const HARNESS_BENCH_TRAP_LOOP: [u32; 3] = [
        0xD280_0E28, // mov  x8, #113 (SYS_clock_gettime)
        0xD400_0001, // svc  #0
        0x17FF_FFFE, // b    .Lbench_trap_loop
    ];

    fn map_code(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        insns: &[u32],
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc code");
        let dst = region.base as *mut u32;
        for (i, &w) in insns.iter().enumerate() {
            // SAFETY: `region.base` points to 4096 writable bytes in the warden.
            unsafe { dst.add(i).write_volatile(w) };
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

    fn map_rw_data(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc data");
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map data");
        region
    }

    pub fn run() {
        unsafe extern "C" {
            fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
        }

        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(599),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.release` after dropping `space`.
        let vdso =
            unsafe { install_arm64_vdso(&host, &platform, space) }.expect("install_arm64_vdso");
        let img = build_arm64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).unwrap();

        let vdso_code_addr = 0x0000_0000_0060_0000u64;
        let trap_code_addr = 0x0000_0000_0061_0000u64;
        let data_addr = 0x0000_0000_0062_0000u64;
        let vdso_code = map_code(
            &host,
            &platform,
            space,
            vdso_code_addr,
            &HARNESS_BENCH_VDSO_LOOP,
        );
        let trap_code = map_code(
            &host,
            &platform,
            space,
            trap_code_addr,
            &HARNESS_BENCH_TRAP_LOOP,
        );
        let data = map_rw_data(&host, &platform, space, data_addr);

        // Warm up runner thread & vDSO caches.
        {
            let mut regs = Regs::default();
            regs.pt.pc = vdso_code_addr;
            regs.pt.x[19] = gettime_addr;
            regs.pt.x[20] = data_addr;
            regs.pt.x[21] = 1_000;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }

        // 1. Guest `__kernel_clock_gettime(CLOCK_MONOTONIC)` via arm64 vDSO (100,000 calls x 5 runs).
        const VDSO_CALLS: u64 = 100_000;
        const ROUNDS: usize = 5;
        let mut vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut regs = Regs::default();
            regs.pt.pc = vdso_code_addr;
            regs.pt.x[19] = gettime_addr;
            regs.pt.x[20] = data_addr;
            regs.pt.x[21] = VDSO_CALLS;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("vdso run");
            let dt = t0.elapsed();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[21], 0);
            vdso_ns_per_call.push(dt.as_nanos() as f64 / VDSO_CALLS as f64);
        }

        // 2. Guest trapping `svc #0` `SYS_CLOCK_GETTIME` inside PtracePlatform (2,000 calls).
        const TRAP_CALLS: usize = 2_000;
        let mut trap_samples_ns = Vec::with_capacity(TRAP_CALLS);
        let mut trap_regs = Regs::default();
        trap_regs.pt.pc = trap_code_addr;
        trap_regs.pt.x[1] = data_addr;
        for _ in 0..TRAP_CALLS {
            trap_regs.pt.x[0] = CLOCK_MONOTONIC as u64;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut trap_regs).expect("trap run");
            debug_assert_eq!(exit, Exit::Syscall);
            debug_assert_eq!(trap_regs.pt.x[8], SYS_CLOCK_GETTIME);
            debug_assert_eq!(trap_regs.pt.x[0], CLOCK_MONOTONIC as u64);
            let now_ns = host.monotonic_nanos();
            let ts = Timespec::from_nanos(now_ns);
            // SAFETY: `data.base` is mapped RW in the warden.
            unsafe {
                (data.base as *mut Timespec).write_volatile(ts);
            }
            trap_regs.pt.x[0] = 0;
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

        // 4. Native Linux raw `SYS_clock_gettime` syscall via `LinuxHost::monotonic_nanos` (100,000 calls x 5 runs).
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
        let cntfrq = read_cntfrq_el0();

        println!("=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0={cntfrq} Hz) ===");
        println!(
            "Guest rvisor arm64 vDSO (100,000 calls x {ROUNDS}, 0 traps): avg={vdso_avg:.2} ns/call (min={vdso_min:.2}, max={vdso_max:.2})"
        );
        println!(
            "Guest ptrace svc #0 trap (2,000 calls):                    avg={:.2} us/call ({trap_avg_ns:.0} ns, p50={:.2} us, p95={:.2} us)",
            trap_avg_ns / 1_000.0,
            trap_p50_ns / 1_000.0,
            trap_p95_ns / 1_000.0
        );
        println!(
            "Native Linux clock_gettime (libc/vDSO, 100,000 x {ROUNDS}): avg={nat_v_avg:.2} ns/call (min={nat_v_min:.2}, max={nat_v_max:.2})"
        );
        println!(
            "Native Linux clock_gettime (raw svc #0, 100,000 x {ROUNDS}): avg={nat_s_avg:.2} ns/call (min={nat_s_min:.2}, max={nat_s_max:.2})"
        );
        println!("Speedup (rvisor arm64 vDSO vs ptrace svc #0): {speedup_vs_ptrace:.1}x");

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(data.id).unwrap();
        host.release_region(trap_code.id).unwrap();
        host.release_region(vdso_code.id).unwrap();
    }
}
