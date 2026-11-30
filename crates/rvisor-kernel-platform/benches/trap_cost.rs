//! Head-to-head Linux (x86-64 & arm64) platform trap-cost and MM-operation benchmark.
//!
//! Compares in one optimized invocation on the same host:
//! 1. Native Linux raw `SYS_getpid` (`syscall` / `svc #0` instruction).
//! 2. [`PtracePlatform`] (`PTRACE_SYSEMU`).
//! 3. [`SeccompTrapPlatform`] pure-futex (`spin_ns = 0`).
//! 4. [`SeccompTrapPlatform`] default spin-then-futex (`spin_ns = 50_000`).
//! 5. On x86-64: [`KvmPlatform`] (`LSTAR` + `KVM_SYNC_X86_REGS`), skipped cleanly if `/dev/kvm` is absent.
//!
//! Also measures the full 4 KiB page-fault round trip
//! (`#PF -> Platform::map 4 KiB -> Platform::run resume -> next #PF`) and
//! `Platform::map`, `Platform::protect`, and `Platform::unmap` (4 KiB)
//! across every available backend, plus (on x86-64) `KvmPlatform` bulk MM
//! (256 MiB and 4 GiB) comparing 4 KiB leaf PTEs against 2 MiB leaf PDEs (`PDE_PS`).
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench trap_cost`

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("trap_cost benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    arm64_bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod host_clocks {
    use core::arch::asm;
    use std::hint::black_box;
    use std::time::Instant;

    use rvisor_kernel_abi::time::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME, Timespec};
    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::LinuxHost;

    const CLOCK_WARMUP: usize = 10_000;
    const CLOCK_ITERS: usize = 500_000;

    #[cfg(target_arch = "x86_64")]
    const SYS_CLOCK_GETTIME: usize = 228;
    #[cfg(target_arch = "aarch64")]
    const SYS_CLOCK_GETTIME: usize = 113;

    #[inline(always)]
    fn raw_clock_gettime_nanos(clock_id: i32) -> u64 {
        let mut ts = Timespec::default();
        let ret: isize;
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `SYS_clock_gettime` writes a valid `Timespec` into `&mut ts`.
        unsafe {
            asm!(
                "syscall",
                inlateout("rax") SYS_CLOCK_GETTIME as isize => ret,
                in("rdi") clock_id as isize,
                in("rsi") &mut ts as *mut Timespec,
                out("rcx") _,
                out("r11") _,
                options(nostack)
            );
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: `SYS_clock_gettime` writes a valid `Timespec` into `&mut ts`.
        unsafe {
            asm!(
                "svc #0",
                in("x8") SYS_CLOCK_GETTIME,
                inlateout("x0") clock_id as isize => ret,
                in("x1") &mut ts as *mut Timespec,
                options(nostack)
            );
        }
        debug_assert_eq!(ret, 0);
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    }

    fn measure_ns(mut f: impl FnMut() -> u64) -> f64 {
        for _ in 0..CLOCK_WARMUP {
            black_box(f());
        }
        let t0 = Instant::now();
        for _ in 0..CLOCK_ITERS {
            black_box(f());
        }
        t0.elapsed().as_nanos() as f64 / (CLOCK_ITERS as f64)
    }

    pub fn run(host: &LinuxHost) {
        println!();
        println!(
            "=== Host Clock Reads (LinuxHost vDSO vs raw SYS_clock_gettime, warmup={CLOCK_WARMUP}, n={CLOCK_ITERS}) ==="
        );
        let rows: [(&str, f64); 7] = [
            (
                "LinuxHost::monotonic_nanos (vDSO)",
                measure_ns(|| host.monotonic_nanos()),
            ),
            (
                "raw SYS_clock_gettime(MONOTONIC)",
                measure_ns(|| raw_clock_gettime_nanos(CLOCK_MONOTONIC)),
            ),
            (
                "LinuxHost::boottime_nanos (vDSO)",
                measure_ns(|| host.boottime_nanos()),
            ),
            (
                "raw SYS_clock_gettime(BOOTTIME)",
                measure_ns(|| raw_clock_gettime_nanos(CLOCK_BOOTTIME)),
            ),
            (
                "LinuxHost::realtime_nanos (vDSO)",
                measure_ns(|| host.realtime_nanos()),
            ),
            (
                "raw SYS_clock_gettime(REALTIME)",
                measure_ns(|| raw_clock_gettime_nanos(CLOCK_REALTIME)),
            ),
            (
                "std::time::Instant::now() (ref)",
                measure_ns(|| {
                    let t = Instant::now();
                    black_box(t);
                    0
                }),
            ),
        ];
        for (label, ns) in rows {
            println!("{label:<36} | mean={:8.1} ns/call", ns);
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_bench {
    use core::arch::asm;
    use std::hint::black_box;
    use std::time::Instant;

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{CpuFeatures, X86_64};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{
        KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
    };

    const PAGE: usize = 4096;
    const PAGE_U64: u64 = 4096;
    const HUGE_2M: usize = 2 * 1024 * 1024;
    const HUGE_2M_U64: u64 = HUGE_2M as u64;
    const SYS_GETPID: u64 = 39;
    const SYS_EXIT: u64 = 60;

    const NATIVE_ITERS: usize = 100_000;
    const TRAP_WARMUP: usize = 500;
    const TRAP_ITERS: usize = 10_000;
    const FAULT_PAGES: usize = 513;
    const FAULT_MEASURED_PER_ROUND: usize = FAULT_PAGES - 1;
    const FAULT_WARMUP_ROUNDS: usize = 1;
    const FAULT_ROUNDS: usize = 5;
    const MM_WARMUP: usize = 50;
    const MM_ITERS: usize = 500;
    const BULK_WARMUP: usize = 3;
    const BULK_ITERS: usize = 15;

    /// Guest x86-64 machine code loop:
    /// ```asm
    /// .loop:
    ///     mov eax, 39     ; b8 27 00 00 00  (SYS_getpid)
    ///     syscall         ; 0f 05
    ///     jmp .loop       ; eb f7           (rel8 = -9)
    /// ```
    const GUEST_GETPID_LOOP: [u8; 9] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7];

    /// Guest x86-64 demand-fault loop:
    /// Inputs: `rdi = base_va` (page-aligned unmapped window), `rcx = page_count`.
    /// ```asm
    /// .loop:
    ///     mov byte ptr [rdi], 1       ; c6 07 01                (3B) -> #PF(WRITE)
    ///     add rdi, 4096               ; 48 81 c7 00 10 00 00    (7B)
    ///     dec rcx                     ; 48 ff c9                (3B)
    ///     jnz .loop                   ; 75 f1                   (2B, rel8 = -15)
    ///     mov eax, 60                 ; b8 3c 00 00 00          (5B, SYS_exit)
    ///     syscall                     ; 0f 05                   (2B)
    /// ```
    const GUEST_PAGE_FAULT_LOOP: [u8; 22] = [
        0xc6, 0x07, 0x01, // mov byte ptr [rdi], 1
        0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add rdi, 4096
        0x48, 0xff, 0xc9, // dec rcx
        0x75, 0xf1, // jnz -15
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60 (SYS_exit)
        0x0f, 0x05, // syscall
    ];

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

    /// Measure the full guest page-fault round trip:
    ///   guest store -> `#PF(WRITE)` exit -> warden `Platform::map(4 KiB)` -> `Platform::run` resume
    ///   -> store completes -> advance to next page -> next `#PF(WRITE)`.
    ///
    /// Backing pages are pre-zeroed/resident so this isolates pure `Platform` fault delivery +
    /// 4 KiB mapping + resume overhead (complemented by `runsc_scoreboard`, which measures
    /// full anonymous `mmap` + zero-fill demand paging end-to-end against native Linux & `runsc`).
    fn bench_platform_page_faults(
        name: &str,
        host: &LinuxHost,
        platform: &dyn Platform,
        vcpu_id: u32,
    ) -> Stats {
        let code_reg = host.alloc_backing(PAGE).expect("alloc fault code backing");
        let data_len = FAULT_PAGES * PAGE;
        let data_reg = host
            .alloc_backing(data_len)
            .expect("alloc fault data backing");

        // SAFETY: `code_reg.base` and `data_reg.base` point to freshly allocated writable regions.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GUEST_PAGE_FAULT_LOOP.as_ptr(),
                code_reg.base as *mut u8,
                GUEST_PAGE_FAULT_LOOP.len(),
            );
            // Pre-fault the host memfd backing pages so measurements isolate Platform fault+map+resume.
            for p in 0..FAULT_PAGES {
                core::ptr::write_volatile((data_reg.base + p * PAGE) as *mut u8, 0);
            }
        }

        let space = platform.new_address_space().expect("new_address_space");
        let code_va = 0x0000_0000_0040_0000u64;
        let fault_base_va = 0x0000_0000_0080_0000u64;
        let fault_len_u64 = data_len as u64;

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
            .expect("map fault loop code");

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(vcpu_id),
                cpu_features: CpuFeatures::default(),
            })
            .expect("new_vcpu");

        let expected_access = if platform.caps().precise_fault_access {
            Access::WRITE
        } else {
            Access::UNKNOWN
        };

        let mut samples = Vec::with_capacity(FAULT_ROUNDS * FAULT_MEASURED_PER_ROUND);

        for round in 0..(FAULT_WARMUP_ROUNDS + FAULT_ROUNDS) {
            let measure = round >= FAULT_WARMUP_ROUNDS;
            let mut regs = X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
            regs.rdi = fault_base_va;
            regs.rcx = FAULT_PAGES as u64;

            // Enter guest and observe the first `#PF(WRITE)` at `fault_base_va`.
            let mut exit = platform.run(vcpu, space, &mut regs).expect("initial fault");
            for page_idx in 0..FAULT_PAGES {
                let expected_va = fault_base_va + (page_idx as u64) * PAGE_U64;
                assert_eq!(
                    exit,
                    Exit::Fault {
                        addr: expected_va,
                        access: expected_access,
                    },
                    "{name}: expected #PF({expected_access:?}) at {expected_va:#x}"
                );
                let t0 = Instant::now();
                platform
                    .map(
                        space,
                        GuestRange::new(expected_va, PAGE_U64),
                        MapSource::Extents(ExtentRun {
                            region: data_reg.id,
                            offset: (page_idx as u64) * PAGE_U64,
                            len: PAGE_U64,
                        }),
                        Prot::READ.union(Prot::WRITE),
                    )
                    .expect("demand-map faulting page");
                exit = platform
                    .run(vcpu, space, &mut regs)
                    .expect("resume after map");
                let dt = t0.elapsed().as_nanos() as u64;
                // Record only pure `#PF -> map -> resume -> next #PF` samples (exclude the
                // final page whose resume exits via `SYS_exit` rather than a subsequent `#PF`).
                if measure && page_idx + 1 < FAULT_PAGES {
                    samples.push(dt);
                }
            }
            assert_eq!(exit, Exit::Syscall, "{name}: expected final SYS_exit");
            assert_eq!(regs.orig_rax, SYS_EXIT, "{name}: expected SYS_exit");

            // Verify every single page received the guest store, then reset + unmap for next round.
            // SAFETY: `data_reg.base` owns `FAULT_PAGES * PAGE` readable/writable bytes.
            unsafe {
                for p in 0..FAULT_PAGES {
                    let ptr = (data_reg.base + p * PAGE) as *mut u8;
                    assert_eq!(
                        core::ptr::read_volatile(ptr),
                        1,
                        "{name}: guest store missing on page {p}"
                    );
                    core::ptr::write_volatile(ptr, 0);
                }
            }
            platform
                .unmap(space, GuestRange::new(fault_base_va, fault_len_u64))
                .expect("unmap fault window between rounds");
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(data_reg.id).expect("release data");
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
        println!(
            "=== x86-64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup={FAULT_WARMUP_ROUNDS}x{FAULT_MEASURED_PER_ROUND}, n={} faults) ===",
            FAULT_ROUNDS * FAULT_MEASURED_PER_ROUND
        );
        let ptrace_pf = bench_platform_page_faults("ptrace-pf", &host, &ptrace, 11);
        print_trap_row("PtracePlatform (fault+map+resume)", &ptrace_pf);

        let st_futex_pf = bench_platform_page_faults("systrap-futex-pf", &host, &systrap_futex, 12);
        print_trap_row("SeccompTrapPlatform (spin_ns=0)", &st_futex_pf);

        let st_spin_pf = bench_platform_page_faults("systrap-spin-pf", &host, &systrap_spin, 13);
        print_trap_row("SeccompTrapPlatform (spin_ns=50us)", &st_spin_pf);

        if let Some(ref kvm) = kvm_opt {
            let kvm_pf = bench_platform_page_faults("kvm-pf", &host, kvm, 14);
            let nested = std::fs::read_to_string("/proc/cpuinfo")
                .map(|s| {
                    s.lines().any(|l| {
                        l.starts_with("flags")
                            && l.split_whitespace().any(|tok| tok == "hypervisor")
                    })
                })
                .unwrap_or(false);
            let kvm_label = if nested {
                "KvmPlatform (nested virt)"
            } else {
                "KvmPlatform (bare-metal)"
            };
            print_trap_row(kvm_label, &kvm_pf);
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

            println!();
            println!(
                "=== x86-64 KvmPlatform Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (warmup={BULK_WARMUP}, n={BULK_ITERS}) ==="
            );
            for (label, size_bytes) in [
                ("256 MiB", 256usize * 1024 * 1024),
                ("4 GiB", 4usize * 1024 * 1024 * 1024),
            ] {
                bench_kvm_bulk_mm(&host, kvm, label, size_bytes);
            }
        } else {
            println!("{:<36} | skipped (/dev/kvm unavailable)", "KvmPlatform");
        }

        crate::host_clocks::run(&host);
    }

    fn bench_kvm_bulk_mm(host: &LinuxHost, kvm: &KvmPlatform, label: &str, size_bytes: usize) {
        let len_u64 = size_bytes as u64;
        // Single sparse `memfd` backing (zero pages touched -> negligible host RSS).
        let backing = match host.alloc_backing(size_bytes) {
            Ok(b) => b,
            Err(e) => {
                println!("{label:<22} | skipped (alloc_backing failed: {e:?})");
                return;
            }
        };
        let src = MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: len_u64,
        });

        // Unaligned (+4 KiB) VA forces the 4 KiB PTE path; 2 MiB-aligned VA uses 2 MiB leaf PDEs.
        let va_4k = 0x0000_0001_0000_1000u64;
        let va_2m = 0x0000_0002_0000_0000u64;

        for (mode, va, expected_huge) in [("4 KiB PTEs", va_4k, false), ("2 MiB PDEs", va_2m, true)]
        {
            // Dedicated address space per mode so `pt_pages` reflects exact isolated PT usage.
            let space = kvm.new_address_space().expect("new_address_space");
            let range = GuestRange::new(va, len_u64);
            let mut pt_pages_after_map = 0usize;
            let mut huge_pdes_after_map = 0usize;
            let mut small_ptes_after_map = 0usize;

            for _ in 0..BULK_WARMUP {
                kvm.map(space, range, src, Prot::READ.union(Prot::WRITE))
                    .expect("warmup bulk map");
                kvm.protect(space, range, Prot::READ)
                    .expect("warmup bulk protect");
                kvm.unmap(space, range).expect("warmup bulk unmap");
            }

            let mut map_samples = Vec::with_capacity(BULK_ITERS);
            let mut prot_samples = Vec::with_capacity(BULK_ITERS);
            let mut unmap_samples = Vec::with_capacity(BULK_ITERS);

            for iter in 0..BULK_ITERS {
                let t0 = Instant::now();
                kvm.map(space, range, src, Prot::READ.union(Prot::WRITE))
                    .expect("bulk map");
                map_samples.push(t0.elapsed().as_nanos() as u64);

                if iter == 0 {
                    let st = kvm.page_table_stats(space).expect("page_table_stats");
                    pt_pages_after_map = st.pt_pages;
                    huge_pdes_after_map = st.huge_pdes;
                    small_ptes_after_map = st.small_ptes;
                    if expected_huge {
                        assert_eq!(st.huge_pdes, (len_u64 / HUGE_2M_U64) as usize);
                        assert_eq!(st.small_ptes, 0);
                    } else {
                        assert_eq!(st.huge_pdes, 0);
                        assert_eq!(st.small_ptes, (len_u64 / PAGE_U64) as usize);
                    }
                }

                let t1 = Instant::now();
                kvm.protect(space, range, Prot::READ).expect("bulk protect");
                prot_samples.push(t1.elapsed().as_nanos() as u64);

                let t2 = Instant::now();
                kvm.unmap(space, range).expect("bulk unmap");
                unmap_samples.push(t2.elapsed().as_nanos() as u64);
            }

            let sm = summarize(&mut map_samples);
            let sp = summarize(&mut prot_samples);
            let su = summarize(&mut unmap_samples);
            println!(
                "{:<22} | map p50={:8.2} us | wp-protect p50={:8.2} us | unmap p50={:8.2} us | pt_pages={:<5} ({} KiB, huge={}, small={})",
                format!("{label} ({mode})"),
                sm.p50_ns / 1_000.0,
                sp.p50_ns / 1_000.0,
                su.p50_ns / 1_000.0,
                pt_pages_after_map,
                pt_pages_after_map * 4,
                huge_pdes_after_map,
                small_ptes_after_map,
            );
            kvm.destroy_address_space(space)
                .expect("destroy_address_space");
        }

        host.release_region(backing.id)
            .expect("release sparse backing");
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_bench {
    use core::arch::asm;
    use std::hint::black_box;
    use std::time::Instant;

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::Arm64;
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{
        LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
    };

    const PAGE: usize = 4096;
    const PAGE_U64: u64 = 4096;
    const SYS_GETPID: u64 = 172;
    const SYS_EXIT: u64 = 93;

    const NATIVE_ITERS: usize = 100_000;
    const TRAP_WARMUP: usize = 500;
    const TRAP_ITERS: usize = 10_000;
    const FAULT_PAGES: usize = 513;
    const FAULT_MEASURED_PER_ROUND: usize = FAULT_PAGES - 1;
    const FAULT_WARMUP_ROUNDS: usize = 1;
    const FAULT_ROUNDS: usize = 5;
    const MM_WARMUP: usize = 50;
    const MM_ITERS: usize = 500;

    /// Guest arm64 machine code loop:
    /// ```asm
    /// .loop:
    ///     mov x8, #172    ; 0xd2801588 (SYS_getpid)
    ///     svc #0          ; 0xd4000001
    ///     b .loop         ; 0x17fffffe (-8 bytes)
    /// ```
    const GUEST_GETPID_LOOP: [u32; 3] = [0xD280_1588, 0xD400_0001, 0x17FF_FFFE];

    /// Guest arm64 demand-fault loop:
    /// Inputs: `x0 = base_va` (page-aligned unmapped window), `x1 = page_count`, `x2 = 1`.
    /// ```asm
    /// .loop:
    ///     strb w2, [x0]           ; 0x39000002 -> #PF(WRITE)
    ///     add  x0, x0, #4096      ; 0x91400400 (imm12=1, lsl #12)
    ///     subs x1, x1, #1         ; 0xf1000421
    ///     b.ne .loop              ; 0x54ffffa1 (-12 bytes)
    ///     mov  x8, #93            ; 0xd2800ba8 (SYS_exit)
    ///     svc  #0                 ; 0xd4000001
    /// ```
    const GUEST_PAGE_FAULT_LOOP: [u32; 6] = [
        0x3900_0002, // strb w2, [x0]
        0x9140_0400, // add  x0, x0, #4096
        0xF100_0421, // subs x1, x1, #1
        0x54FF_FFA1, // b.ne -12
        0xD280_0BA8, // mov  x8, #93 (SYS_exit)
        0xD400_0001, // svc  #0
    ];

    #[inline(always)]
    fn native_sys_getpid() -> i64 {
        let ret: i64;
        // SAFETY: `SYS_getpid` (172) is a read-only Linux syscall with no memory side effects.
        unsafe {
            asm!(
                "svc #0",
                in("x8") SYS_GETPID,
                lateout("x0") ret,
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
                code_reg.base as *mut u32,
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
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");

        let mut regs = Arm64::init_user_regs(code_va, 0x0000_0000_0050_0000);

        for _ in 0..TRAP_WARMUP {
            let exit = platform.run(vcpu, space, &mut regs).expect("warmup run");
            assert_eq!(exit, Exit::Syscall, "{name}: expected Exit::Syscall");
            assert_eq!(regs.pt.x[8], SYS_GETPID, "{name}: expected SYS_getpid");
            regs.pt.x[0] = 1234;
        }

        let mut samples = Vec::with_capacity(TRAP_ITERS);
        for _ in 0..TRAP_ITERS {
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("measured run");
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(exit, Exit::Syscall, "{name}: expected Exit::Syscall");
            assert_eq!(regs.pt.x[8], SYS_GETPID, "{name}: expected SYS_getpid");
            regs.pt.x[0] = 1234;
            samples.push(dt);
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(code_reg.id).expect("release code");

        summarize(&mut samples)
    }

    /// Measure the full arm64 guest page-fault round trip:
    ///   guest `strb` -> `#PF(WRITE)` exit -> warden `Platform::map(4 KiB)` -> `Platform::run` resume
    ///   -> store completes -> advance to next page -> next `#PF(WRITE)`.
    fn bench_platform_page_faults(
        name: &str,
        host: &LinuxHost,
        platform: &dyn Platform,
        vcpu_id: u32,
    ) -> Stats {
        let code_reg = host.alloc_backing(PAGE).expect("alloc fault code backing");
        let data_len = FAULT_PAGES * PAGE;
        let data_reg = host
            .alloc_backing(data_len)
            .expect("alloc fault data backing");

        // SAFETY: `code_reg.base` and `data_reg.base` point to freshly allocated writable regions.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GUEST_PAGE_FAULT_LOOP.as_ptr(),
                code_reg.base as *mut u32,
                GUEST_PAGE_FAULT_LOOP.len(),
            );
            // Pre-fault the host memfd backing pages so measurements isolate Platform fault+map+resume.
            for p in 0..FAULT_PAGES {
                core::ptr::write_volatile((data_reg.base + p * PAGE) as *mut u8, 0);
            }
        }

        let space = platform.new_address_space().expect("new_address_space");
        let code_va = 0x0000_0000_0040_0000u64;
        let fault_base_va = 0x0000_0000_0080_0000u64;
        let fault_len_u64 = data_len as u64;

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
            .expect("map fault loop code");

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(vcpu_id),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");

        let expected_access = if platform.caps().precise_fault_access {
            Access::WRITE
        } else {
            Access::UNKNOWN
        };

        let mut samples = Vec::with_capacity(FAULT_ROUNDS * FAULT_MEASURED_PER_ROUND);

        for round in 0..(FAULT_WARMUP_ROUNDS + FAULT_ROUNDS) {
            let measure = round >= FAULT_WARMUP_ROUNDS;
            let mut regs = Arm64::init_user_regs(code_va, 0x0000_0000_0050_0000);
            regs.pt.x[0] = fault_base_va;
            regs.pt.x[1] = FAULT_PAGES as u64;
            regs.pt.x[2] = 1;

            // Enter guest and observe the first `#PF(WRITE)` at `fault_base_va`.
            let mut exit = platform.run(vcpu, space, &mut regs).expect("initial fault");
            for page_idx in 0..FAULT_PAGES {
                let expected_va = fault_base_va + (page_idx as u64) * PAGE_U64;
                assert_eq!(
                    exit,
                    Exit::Fault {
                        addr: expected_va,
                        access: expected_access,
                    },
                    "{name}: expected #PF({expected_access:?}) at {expected_va:#x}"
                );
                let t0 = Instant::now();
                platform
                    .map(
                        space,
                        GuestRange::new(expected_va, PAGE_U64),
                        MapSource::Extents(ExtentRun {
                            region: data_reg.id,
                            offset: (page_idx as u64) * PAGE_U64,
                            len: PAGE_U64,
                        }),
                        Prot::READ.union(Prot::WRITE),
                    )
                    .expect("demand-map faulting page");
                exit = platform
                    .run(vcpu, space, &mut regs)
                    .expect("resume after map");
                let dt = t0.elapsed().as_nanos() as u64;
                if measure && page_idx + 1 < FAULT_PAGES {
                    samples.push(dt);
                }
            }
            assert_eq!(exit, Exit::Syscall, "{name}: expected final SYS_exit");
            assert_eq!(regs.pt.x[8], SYS_EXIT, "{name}: expected SYS_exit");

            // Verify every single page received the guest store, then reset + unmap for next round.
            // SAFETY: `data_reg.base` owns `FAULT_PAGES * PAGE` readable/writable bytes.
            unsafe {
                for p in 0..FAULT_PAGES {
                    let ptr = (data_reg.base + p * PAGE) as *mut u8;
                    assert_eq!(
                        core::ptr::read_volatile(ptr),
                        1,
                        "{name}: guest store missing on page {p}"
                    );
                    core::ptr::write_volatile(ptr, 0);
                }
            }
            platform
                .unmap(space, GuestRange::new(fault_base_va, fault_len_u64))
                .expect("unmap fault window between rounds");
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(data_reg.id).expect("release data");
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
            "=== arm64 Syscall Trap Cost (SYS_getpid, warmup={TRAP_WARMUP}, n={TRAP_ITERS}) ==="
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
        print_trap_row(
            "SeccompTrapPlatform (default, adaptive 50us)",
            &st_spin_traps,
        );

        println!();
        println!(
            "=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup={FAULT_WARMUP_ROUNDS}x{FAULT_MEASURED_PER_ROUND}, n={} faults) ===",
            FAULT_ROUNDS * FAULT_MEASURED_PER_ROUND
        );
        let ptrace_pf = bench_platform_page_faults("ptrace-pf", &host, &ptrace, 11);
        print_trap_row("PtracePlatform (fault+map+resume)", &ptrace_pf);

        let st_futex_pf = bench_platform_page_faults("systrap-futex-pf", &host, &systrap_futex, 12);
        print_trap_row("SeccompTrapPlatform (spin_ns=0)", &st_futex_pf);

        let st_spin_pf = bench_platform_page_faults("systrap-spin-pf", &host, &systrap_spin, 13);
        print_trap_row("SeccompTrapPlatform (default, adaptive 50us)", &st_spin_pf);

        println!();
        println!("=== arm64 Platform MM Operations (4 KiB, warmup={MM_WARMUP}, n={MM_ITERS}) ===");
        let (pm, pp, pu) = bench_platform_mm(&host, &ptrace);
        print_mm_row("PtracePlatform", &pm, &pp, &pu);

        let (sfm, sfp, sfu) = bench_platform_mm(&host, &systrap_futex);
        print_mm_row("SeccompTrapPlatform (spin_ns=0)", &sfm, &sfp, &sfu);

        let (ssm, ssp, ssu) = bench_platform_mm(&host, &systrap_spin);
        print_mm_row(
            "SeccompTrapPlatform (default, adaptive 50us)",
            &ssm,
            &ssp,
            &ssu,
        );

        crate::host_clocks::run(&host);
    }
}
