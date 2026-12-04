//! Arm64 Linux `PtracePlatform` & `LinuxHost` latency/throughput benchmark.
//!
//! Measures:
//! 1. `svc #0` syscall round-trip latency (production unconditional `NT_ARM_SYSTEM_CALL=-1`,
//!    conditional `NT_ARM_SYSTEM_CALL=-1`, and raw `PTRACE_SYSEMU` without the `x7` workaround).
//! 2. `Platform::map`, `Platform::protect`, and `Platform::unmap` latencies.
//! 3. Cross-thread `Platform::kick` wake latency.
//! 4. `LinuxHost::dirty_pages` throughput over a 16 MiB private file mapping.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench r3_ptrace_arm64`

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn main() {
    eprintln!("r3_ptrace_arm64 benchmark requires Linux aarch64");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    arm64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_bench {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    const INSN_SVC0: u32 = 0xD400_0001;
    const INSN_B_SELF: u32 = 0x1400_0000;
    const INSN_B_BACK1: u32 = 0x17FF_FFFF;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let pid = std::process::id();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create unique temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_insns(region: &HostRegion, insns: &[u32]) {
        let dst = region.base as *mut u32;
        for (i, &w) in insns.iter().enumerate() {
            // SAFETY: `region.base` points to 4096 writable bytes in the warden.
            unsafe { dst.add(i).write_volatile(w) };
        }
    }

    fn map_code(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        addr: u64,
        insns: &[u32],
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc code");
        write_insns(&region, insns);
        platform
            .map(
                space,
                GuestRange::new(addr, 4096),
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

    fn stats(mut v: Vec<u64>) -> (f64, f64, f64) {
        v.sort_unstable();
        let avg = (v.iter().sum::<u64>() as f64 / v.len() as f64) / 1_000.0;
        let p50 = v[v.len() / 2] as f64 / 1_000.0;
        let p95 = v[(v.len() * 95) / 100] as f64 / 1_000.0;
        (avg, p50, p95)
    }

    pub fn run() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(900),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0200_0000u64;
        let data_addr = 0x0000_0000_0201_0000u64;
        // Offset 0: `svc #0; b #-4`
        // Offset 8: `b .`
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[INSN_SVC0, INSN_B_BACK1, INSN_B_SELF],
        );

        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[8] = 172;
        regs.pt.x[7] = 0x7777;

        // Warm up runner thread & stub caches.
        for _ in 0..50 {
            regs.pt.pc = code_addr;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }

        // 1. Syscall round-trip WITH x7 workaround + unconditional NT_ARM_SYSTEM_CALL=-1 (production).
        let syscall_iters = 2_000usize;
        let mut samples_with = Vec::with_capacity(syscall_iters);
        for _ in 0..syscall_iters {
            regs.pt.pc = code_addr;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("run");
            samples_with.push(t0.elapsed().as_nanos() as u64);
            debug_assert_eq!(exit, Exit::Syscall);
        }

        // 2. Syscall round-trip WITH x7 workaround + conditional NT_ARM_SYSTEM_CALL=-1 (pre-read NT_PRSTATUS).
        let mut samples_cond = Vec::with_capacity(syscall_iters);
        for _ in 0..syscall_iters {
            regs.pt.pc = code_addr;
            let t0 = Instant::now();
            let exit = platform
                .run_with_conditional_syscallno_clear_for_bench(vcpu, space, &mut regs)
                .expect("run conditional");
            samples_cond.push(t0.elapsed().as_nanos() as u64);
            debug_assert_eq!(exit, Exit::Syscall);
        }

        // 3. Syscall round-trip WITHOUT x7 workaround (raw PTRACE_SYSEMU baseline).
        let mut samples_without = Vec::with_capacity(syscall_iters);
        for _ in 0..syscall_iters {
            regs.pt.pc = code_addr;
            let t0 = Instant::now();
            let exit = platform
                .run_without_x7_workaround_for_bench(vcpu, space, &mut regs)
                .expect("run without x7");
            samples_without.push(t0.elapsed().as_nanos() as u64);
            debug_assert_eq!(exit, Exit::Syscall);
        }

        // 4. Platform::map, protect, unmap latencies.
        let data = host.alloc_backing(4096).expect("alloc data");
        let extent = MapSource::Extents(ExtentRun {
            region: data.id,
            offset: 0,
            len: 4096,
        });
        let map_iters = 500usize;
        let mut map_ns = Vec::with_capacity(map_iters);
        let mut prot_ns = Vec::with_capacity(map_iters);
        let mut unmap_ns = Vec::with_capacity(map_iters);
        for _ in 0..map_iters {
            let t0 = Instant::now();
            platform
                .map(
                    space,
                    GuestRange::new(data_addr, 4096),
                    extent,
                    Prot::READ.union(Prot::WRITE),
                )
                .expect("map");
            map_ns.push(t0.elapsed().as_nanos() as u64);

            let t1 = Instant::now();
            platform
                .protect(space, GuestRange::new(data_addr, 4096), Prot::READ)
                .expect("protect");
            prot_ns.push(t1.elapsed().as_nanos() as u64);

            let t2 = Instant::now();
            platform
                .unmap(space, GuestRange::new(data_addr, 4096))
                .expect("unmap");
            unmap_ns.push(t2.elapsed().as_nanos() as u64);
        }

        // 5. Cross-thread Platform::kick wake latency.
        let kick_iters = 50usize;
        let mut kick_ns = Vec::with_capacity(kick_iters);
        for _ in 0..kick_iters {
            let mut spin_regs = Regs::default();
            spin_regs.pt.pc = code_addr + 8; // `b .`
            let elapsed = thread::scope(|s| {
                let h = s.spawn(|| platform.run(vcpu, space, &mut spin_regs));
                thread::sleep(Duration::from_millis(1));
                let t0 = Instant::now();
                platform.kick(vcpu).expect("kick");
                let exit = h.join().expect("join").expect("run");
                let dt = t0.elapsed().as_nanos() as u64;
                assert_eq!(exit, Exit::Kicked);
                dt
            });
            kick_ns.push(elapsed);
        }

        // 6. LinuxHost::dirty_pages throughput over a 16 MiB private file mapping.
        let tmp = TempDir::new("bench-pagemap");
        let file_path = tmp.path().join("16m.bin");
        let file_size = 16 * 1024 * 1024;
        fs::write(&file_path, vec![0x5Au8; file_size]).expect("write 16 MiB");
        let src_id = host
            .register_readonly_path(&file_path)
            .expect("register 16M");
        let priv_reg = host
            .map_readonly_private(src_id, 0, file_size)
            .expect("map 16M private");
        // Dirty every 16th page (256 dirty pages out of 4096).
        let num_pages = file_size / 4096;
        for p in (0..num_pages).step_by(16) {
            // SAFETY: `priv_reg.base` points to `file_size` writable private-mapped bytes.
            unsafe { *((priv_reg.base as *mut u8).add(p * 4096)) = 0xAA };
        }
        let mut bm = vec![0u64; num_pages.div_ceil(64)];
        let dirty_iters = 100usize;
        let t_pm = Instant::now();
        let mut last_dirty = 0usize;
        for _ in 0..dirty_iters {
            last_dirty = host
                .dirty_pages(priv_reg.id, 0, num_pages, &mut bm)
                .expect("dirty_pages");
        }
        let pm_total_ns = t_pm.elapsed().as_nanos() as f64;
        let pm_per_scan_us = (pm_total_ns / dirty_iters as f64) / 1_000.0;
        let pm_mib_per_s = (16.0 * dirty_iters as f64) / (pm_total_ns / 1e9);

        let (w_avg, w_p50, w_p95) = stats(samples_with);
        let (c_avg, c_p50, c_p95) = stats(samples_cond);
        let (wo_avg, wo_p50, wo_p95) = stats(samples_without);
        let (m_avg, m_p50, m_p95) = stats(map_ns);
        let (p_avg, p_p50, p_p95) = stats(prot_ns);
        let (u_avg, u_p50, u_p95) = stats(unmap_ns);
        let (k_avg, k_p50, k_p95) = stats(kick_ns);

        println!("=== R3 arm64 Linux PtracePlatform & LinuxHost Benchmarks ===");
        println!(
            "svc #0 round-trip (WITH x7 + uncond NT_ARM_SYSTEM_CALL=-1, n={syscall_iters}): avg={w_avg:.2} us, p50={w_p50:.2} us, p95={w_p95:.2} us"
        );
        println!(
            "svc #0 round-trip (WITH x7 + cond   NT_ARM_SYSTEM_CALL=-1, n={syscall_iters}): avg={c_avg:.2} us, p50={c_p50:.2} us, p95={c_p95:.2} us"
        );
        println!(
            "svc #0 round-trip (WITHOUT x7 workaround, n={syscall_iters}):                  avg={wo_avg:.2} us, p50={wo_p50:.2} us, p95={wo_p95:.2} us"
        );
        println!(
            "x7 + NT_ARM_SYSTEM_CALL workaround delta:                                avg={:.2} us, p50={:.2} us",
            w_avg - wo_avg,
            w_p50 - wo_p50
        );
        println!(
            "unconditional vs conditional NT_ARM_SYSTEM_CALL delta (uncond - cond):   avg={:.2} us, p50={:.2} us",
            w_avg - c_avg,
            w_p50 - c_p50
        );
        println!(
            "Platform::map     (4 KiB, n={map_iters}):                     avg={m_avg:.2} us, p50={m_p50:.2} us, p95={m_p95:.2} us"
        );
        println!(
            "Platform::protect (4 KiB, n={map_iters}):                     avg={p_avg:.2} us, p50={p_p50:.2} us, p95={p_p95:.2} us"
        );
        println!(
            "Platform::unmap   (4 KiB, n={map_iters}):                     avg={u_avg:.2} us, p50={u_p50:.2} us, p95={u_p95:.2} us"
        );
        println!(
            "Platform::kick    (cross-thread, n={kick_iters}):              avg={k_avg:.2} us, p50={k_p50:.2} us, p95={k_p95:.2} us"
        );
        println!(
            "LinuxHost::dirty_pages (16 MiB / {num_pages} pages, {last_dirty} dirty, n={dirty_iters}): avg={pm_per_scan_us:.2} us/scan ({pm_mib_per_s:.1} MiB/s)"
        );

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(priv_reg.id).unwrap();
        host.unregister_source(src_id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(code.id).unwrap();
    }
}
