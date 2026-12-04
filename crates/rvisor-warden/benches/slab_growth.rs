#![forbid(unsafe_code)]

//! Benchmark for Issue #1935 Option 2: growing `ExtentPool` slab sizes
//! (logarithmic doubling from 2 MiB up to a configurable cap).
//!
//! Measures in a single optimised invocation:
//! 1. Sparse 1-page allocation RSS overhead (`VmRSS` / `RssShmem` delta) and
//!    single-page `drain_dirty` cost across slab sizes (`2 MiB`, `64 MiB`,
//!    `256 MiB`, `1 GiB`).
//! 2. 4 GiB touched anonymous memory across `KvmPlatform`, `SeccompTrapPlatform`,
//!    and `PtracePlatform` in 3 interleaved rounds, comparing fixed `2 MiB`
//!    against doubling caps `64 MiB`, `256 MiB`, and `1 GiB` on:
//!    - live `memfd` count (`live_regions`)
//!    - KVM backing memslot count (`KvmPlatform::backing_memslot_count()`)
//!    - alloc + `Platform::map` wall time
//!    - full 4 GiB 4 KiB-page touch wall time
//!    - `ExtentPool::drain_dirty` (+ `Platform::take_dirty`) wall time
//!    - teardown wall time
//! 3. 64 GiB sparse reservation (zero physical page touches) `memfd` count and
//!    RSS delta for growing caps.
//!
//! Run optimised via:
//! `cargo bench -p rvisor-warden --bench slab_growth`

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("slab_growth benchmark requires Linux (LinuxHost + KVM/systrap/ptrace)");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    use rvisor_kernel_core::{GuestRange, MapSource, Platform, Prot};
    use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
    #[cfg(target_arch = "x86_64")]
    use rvisor_kernel_platform::KvmPlatform;
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    use rvisor_kernel_platform::{PtracePlatform, SeccompTrapPlatform};
    use rvisor_warden::runtime::ensure_host_initialized;

    const MIN_SLAB_PAGES: u32 = 512; // 2 MiB
    const EXTENT_PAGES: u32 = 512; // 2 MiB per mapped extent
    const TOTAL_4G_EXTENTS: usize = 2048; // 2048 * 2 MiB = 4 GiB
    const TOTAL_64G_EXTENTS: usize = 32_768; // 32768 * 2 MiB = 64 GiB
    const GUEST_BASE: u64 = 0x1_0000_0000; // 4 GiB guest VA (inside user_mappable)
    const ROUNDS: usize = 3;

    #[derive(Copy, Clone)]
    struct SlabConfig {
        label: &'static str,
        max_pages: u32,
    }

    const CONFIGS: [SlabConfig; 4] = [
        SlabConfig {
            label: "fixed-2MiB",
            max_pages: 512,
        },
        SlabConfig {
            label: "grow-64MiB",
            max_pages: 16_384,
        },
        SlabConfig {
            label: "grow-256MiB",
            max_pages: 65_536,
        },
        SlabConfig {
            label: "grow-1GiB",
            max_pages: 262_144,
        },
    ];

    #[derive(Copy, Clone, Default)]
    struct ProcMemKib {
        vm_rss: u64,
        rss_shmem: u64,
    }

    fn read_proc_mem_kib() -> ProcMemKib {
        let mut out = ProcMemKib::default();
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    out.vm_rss = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssShmem:") {
                    out.rss_shmem = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                }
            }
        }
        out
    }

    fn read_nofile_soft() -> String {
        if let Ok(limits) = fs::read_to_string("/proc/self/limits") {
            for line in limits.lines() {
                if line.starts_with("Max open files") {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 5 {
                        return format!("soft={} hard={}", parts[3], parts[4]);
                    }
                }
            }
        }
        "unknown".to_string()
    }

    fn print_env_header() {
        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let cpu = fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split(':').nth(1))
                    .map(|v| v.trim().to_string())
            })
            .unwrap_or_else(|| "unknown".to_string());
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0);

        println!("=== slab_growth benchmark (Issue #1935 Option 2) ===");
        println!("arch:          {}", std::env::consts::ARCH);
        println!("kernel:        {kernel}");
        println!("cpu:           {cpu}");
        println!("logical_cpus:  {cpus}");
        println!("rlimit_nofile: {}", read_nofile_soft());
        println!(
            "workload_4g:   {} x {} KiB extents (4 GiB touched, {} interleaved rounds)",
            TOTAL_4G_EXTENTS,
            (EXTENT_PAGES as usize * PAGE_SIZE) / 1024,
            ROUNDS
        );
        println!();
    }

    fn run_sparse_1page_rss_check() {
        println!("--- Part 1: Sparse 1-page allocation RSS & dirty-drain overhead ---");
        println!(
            "| {:<12} | {:>12} | {:>14} | {:>14} | {:>14} |",
            "Slab size", "Slab MiB", "VmRSS dKiB", "RssShmem dKiB", "drain_dirty us"
        );
        println!("|---|---:|---:|---:|---:|");

        for cfg in CONFIGS {
            let pool = ExtentPool::with_slab_pages_range(cfg.max_pages, cfg.max_pages);
            let before = read_proc_mem_kib();
            let slice = pool.alloc_extent(1).expect("1-page alloc");
            pool.write_u64(slice.extent, 0, 0xCAFE_BABE_DEAD_BEEF)
                .expect("write page 0");
            let after = read_proc_mem_kib();

            let t0 = Instant::now();
            let drained = pool.drain_dirty();
            let drain_us = t0.elapsed().as_secs_f64() * 1e6;
            assert_eq!(drained.len(), 1);

            let rss_delta = after.vm_rss.saturating_sub(before.vm_rss);
            let shmem_delta = after.rss_shmem.saturating_sub(before.rss_shmem);
            let slab_mib = (cfg.max_pages as usize * PAGE_SIZE) / (1024 * 1024);

            println!(
                "| {:<12} | {:>12} | {:>14} | {:>14} | {:>14.2} |",
                cfg.label, slab_mib, rss_delta, shmem_delta, drain_us
            );

            pool.release_range(slice).expect("release 1-page slice");
            assert_eq!(pool.live_frames(), 0);
            assert_eq!(pool.live_regions(), 0);
        }
        println!();
    }

    #[derive(Copy, Clone, Debug)]
    struct TrialSample {
        live_regions: usize,
        kvm_memslots: Option<usize>,
        map_ms: f64,
        touch_ms: f64,
        drain_ms: f64,
        teardown_ms: f64,
        dirty_pages: usize,
    }

    fn measure_platform_4g<P, F>(
        platform: &P,
        memslot_fn: F,
        cfg: SlabConfig,
    ) -> Result<TrialSample, String>
    where
        P: Platform,
        F: Fn(&P) -> Option<usize>,
    {
        let space = platform
            .new_address_space()
            .map_err(|e| format!("new_address_space: {e:?}"))?;
        let pool = ExtentPool::with_slab_pages_range(MIN_SLAB_PAGES, cfg.max_pages);
        let native_dirty = platform.caps().native_dirty_tracking;
        if native_dirty {
            let _ = platform.set_dirty_tracking(true);
        }

        let mut slices: Vec<ExtentSlice> = Vec::with_capacity(TOTAL_4G_EXTENTS);
        let extent_bytes = (EXTENT_PAGES as u64) * (PAGE_SIZE as u64);

        let t_map = Instant::now();
        for i in 0..TOTAL_4G_EXTENTS {
            let slice = match pool.alloc_extent(EXTENT_PAGES) {
                Ok(s) => s,
                Err(e) => {
                    let _ = platform.destroy_address_space(space);
                    for s in slices {
                        let _ = pool.release_range(s);
                    }
                    return Err(format!("alloc_extent at #{i}: {e:?}"));
                }
            };
            let run = pool
                .extent_run(slice)
                .map_err(|e| format!("extent_run: {e:?}"))?;
            let at = GuestRange::new(GUEST_BASE + (i as u64) * extent_bytes, extent_bytes);
            if let Err(e) = platform.map(
                space,
                at,
                MapSource::Extents(run),
                Prot::READ.union(Prot::WRITE),
            ) {
                let _ = platform.destroy_address_space(space);
                let _ = pool.release_range(slice);
                for s in slices {
                    let _ = pool.release_range(s);
                }
                return Err(format!("platform.map at #{i}: {e:?}"));
            }
            slices.push(slice);
        }
        let map_ms = t_map.elapsed().as_secs_f64() * 1e3;

        let t_touch = Instant::now();
        for (i, slice) in slices.iter().enumerate() {
            let tag = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            for p in 0..EXTENT_PAGES {
                let off = (p as u64) * (PAGE_SIZE as u64);
                pool.write_u64(slice.extent, off, tag ^ (p as u64))
                    .map_err(|e| format!("write_u64: {e:?}"))?;
            }
        }
        let touch_ms = t_touch.elapsed().as_secs_f64() * 1e3;

        let live_regions = pool.live_regions();
        let kvm_memslots = memslot_fn(platform);

        let t_drain = Instant::now();
        let platform_dirty = if native_dirty {
            platform.take_dirty()
        } else {
            None
        };
        let drained = pool.drain_dirty_with_platform(platform_dirty.as_ref());
        let drain_ms = t_drain.elapsed().as_secs_f64() * 1e3;
        let dirty_pages = black_box(drained.len());

        let t_teardown = Instant::now();
        platform
            .destroy_address_space(space)
            .map_err(|e| format!("destroy_address_space: {e:?}"))?;
        for slice in slices {
            pool.release_range(slice)
                .map_err(|e| format!("release_range: {e:?}"))?;
        }
        let teardown_ms = t_teardown.elapsed().as_secs_f64() * 1e3;

        assert_eq!(pool.live_frames(), 0, "leaked frames after teardown");
        assert_eq!(pool.live_regions(), 0, "leaked regions after teardown");

        Ok(TrialSample {
            live_regions,
            kvm_memslots,
            map_ms,
            touch_ms,
            drain_ms,
            teardown_ms,
            dirty_pages,
        })
    }

    fn min_med_max(vals: &[f64]) -> (f64, f64, f64) {
        let mut s = vals.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        (s[0], s[s.len() / 2], s[s.len() - 1])
    }

    fn fmt_spread(vals: &[f64]) -> String {
        let (mn, md, mx) = min_med_max(vals);
        format!("{md:.1} ({mn:.1}..{mx:.1})")
    }

    fn run_platform_suite(
        backend_name: &str,
        run_one: &dyn Fn(SlabConfig) -> Result<TrialSample, String>,
    ) {
        let mut results: [Vec<Result<TrialSample, String>>; 4] = Default::default();
        for round in 0..ROUNDS {
            for (idx, &cfg) in CONFIGS.iter().enumerate() {
                let res = run_one(cfg);
                if let Ok(s) = &res {
                    eprintln!(
                        "[{backend_name} r{round} {}] regions={} memslots={:?} map={:.1}ms touch={:.1}ms drain={:.1}ms teardown={:.1}ms dirty={}",
                        cfg.label,
                        s.live_regions,
                        s.kvm_memslots,
                        s.map_ms,
                        s.touch_ms,
                        s.drain_ms,
                        s.teardown_ms,
                        s.dirty_pages
                    );
                } else if let Err(e) = &res {
                    eprintln!("[{backend_name} r{round} {}] ERROR: {e}", cfg.label);
                }
                results[idx].push(res);
            }
        }

        println!(
            "--- Part 2 ({backend_name}): 4 GiB touched anonymous memory ({ROUNDS} interleaved rounds) ---"
        );
        println!(
            "| {:<12} | {:>7} | {:>8} | {:>22} | {:>22} | {:>22} | {:>22} |",
            "Config",
            "memfds",
            "memslots",
            "alloc+map ms",
            "touch 4GiB ms",
            "drain_dirty ms",
            "teardown ms"
        );
        println!("|---|---:|---:|---:|---:|---:|---:|");

        for (idx, cfg) in CONFIGS.iter().enumerate() {
            let ok_samples: Vec<TrialSample> = results[idx]
                .iter()
                .filter_map(|r| r.as_ref().ok().copied())
                .collect();
            if ok_samples.is_empty() {
                let err = results[idx]
                    .first()
                    .and_then(|r| r.as_ref().err())
                    .map(String::as_str)
                    .unwrap_or("failed");
                println!(
                    "| {:<12} | {:>7} | {:>8} | {:>22} | {:>22} | {:>22} | {:>22} |",
                    cfg.label, "ERR", "ERR", err, "-", "-", "-"
                );
                continue;
            }
            let regions = ok_samples[0].live_regions;
            let memslots = ok_samples[0]
                .kvm_memslots
                .map(|m| m.to_string())
                .unwrap_or_else(|| "n/a".to_string());
            let map_vals: Vec<f64> = ok_samples.iter().map(|s| s.map_ms).collect();
            let touch_vals: Vec<f64> = ok_samples.iter().map(|s| s.touch_ms).collect();
            let drain_vals: Vec<f64> = ok_samples.iter().map(|s| s.drain_ms).collect();
            let td_vals: Vec<f64> = ok_samples.iter().map(|s| s.teardown_ms).collect();

            println!(
                "| {:<12} | {:>7} | {:>8} | {:>22} | {:>22} | {:>22} | {:>22} |",
                cfg.label,
                regions,
                memslots,
                fmt_spread(&map_vals),
                fmt_spread(&touch_vals),
                fmt_spread(&drain_vals),
                fmt_spread(&td_vals),
            );
        }
        println!();
    }

    fn run_sparse_64g_reservation() {
        println!("--- Part 3: 64 GiB sparse ExtentPool reservation (0 pages touched) ---");
        println!(
            "| {:<12} | {:>10} | {:>14} | {:>14} | {:>12} |",
            "Config", "memfds", "VmRSS dKiB", "RssShmem dKiB", "alloc ms"
        );
        println!("|---|---:|---:|---:|---:|");

        // Skip fixed-2MiB (would require 32,768 memfds and hit RLIMIT_NOFILE on default hosts).
        for cfg in &CONFIGS[1..] {
            let pool = ExtentPool::with_slab_pages_range(MIN_SLAB_PAGES, cfg.max_pages);
            let before = read_proc_mem_kib();
            let t0 = Instant::now();
            let mut slices = Vec::with_capacity(TOTAL_64G_EXTENTS);
            let mut err_msg = None;
            for i in 0..TOTAL_64G_EXTENTS {
                match pool.alloc_extent(EXTENT_PAGES) {
                    Ok(s) => slices.push(s),
                    Err(e) => {
                        err_msg = Some(format!("err at #{i}: {e:?}"));
                        break;
                    }
                }
            }
            let alloc_ms = t0.elapsed().as_secs_f64() * 1e3;
            let after = read_proc_mem_kib();
            let regions = pool.live_regions();

            for s in slices {
                let _ = pool.release_range(s);
            }
            assert_eq!(pool.live_frames(), 0);
            assert_eq!(pool.live_regions(), 0);

            if let Some(err) = err_msg {
                println!(
                    "| {:<12} | {:>10} | {:>14} | {:>14} | {:>12} |",
                    cfg.label, err, "-", "-", "-"
                );
            } else {
                println!(
                    "| {:<12} | {:>10} | {:>14} | {:>14} | {:>12.2} |",
                    cfg.label,
                    regions,
                    after.vm_rss.saturating_sub(before.vm_rss),
                    after.rss_shmem.saturating_sub(before.rss_shmem),
                    alloc_ms
                );
            }
        }
        println!();
    }

    pub fn run() {
        let registry = ensure_host_initialized();
        print_env_header();
        run_sparse_1page_rss_check();

        #[cfg(target_arch = "x86_64")]
        {
            let reg = Arc::clone(&registry);
            match KvmPlatform::with_registry(Arc::clone(&reg)) {
                Ok(_) => {
                    run_platform_suite("KvmPlatform", &|cfg| {
                        let p = KvmPlatform::with_registry(Arc::clone(&reg))
                            .map_err(|e| format!("KvmPlatform::with_registry: {e:?}"))?;
                        measure_platform_4g(&p, |k| Some(k.backing_memslot_count()), cfg)
                    });
                }
                Err(e) => {
                    println!("--- Part 2 (KvmPlatform): skipped ({e:?}) ---\n");
                }
            }
        }

        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            let reg = Arc::clone(&registry);
            run_platform_suite("SeccompTrapPlatform", &|cfg| {
                let p = SeccompTrapPlatform::with_registry(Arc::clone(&reg))
                    .map_err(|e| format!("SeccompTrapPlatform::with_registry: {e:?}"))?;
                measure_platform_4g(&p, |_| None, cfg)
            });

            let reg = Arc::clone(&registry);
            run_platform_suite("PtracePlatform", &|cfg| {
                let p = PtracePlatform::with_registry(Arc::clone(&reg))
                    .map_err(|e| format!("PtracePlatform::with_registry: {e:?}"))?;
                measure_platform_4g(&p, |_| None, cfg)
            });
        }

        run_sparse_64g_reservation();
    }
}
