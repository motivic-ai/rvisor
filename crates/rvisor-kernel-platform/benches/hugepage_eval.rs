//! Paired evaluation of selective 2 MiB hugepages (`LinuxHost::advise_hugepage` and
//! `LinuxHost::collapse_hugepage`) for large dense `PrivateAnon` and `SharedMemfd` slabs
//! vs sparse small-sandbox density (#2885).
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench hugepage_eval`

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("hugepage_eval benchmark requires Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux_bench::run();
}

#[cfg(target_os = "linux")]
mod linux_bench {
    use core::ffi::{c_int, c_long, c_void};
    use std::fs;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::time::Instant;

    use rvisor_kernel_core::{Host, HostRegion};
    use rvisor_kernel_platform::LinuxHost;

    const PAGE: usize = 4096;
    const TWO_MIB: usize = 2 * 1024 * 1024;
    const DENSE_BYTES: usize = 64 * 1024 * 1024; // 64 MiB (32 x 2 MiB PMDs, 16,384 x 4 KiB pages)
    const DENSE_PAGES: usize = DENSE_BYTES / PAGE;
    const SPARSE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
    const SPARSE_PAGES: usize = SPARSE_BYTES / PAGE;
    const SPARSE_TOUCHES: usize = 16;
    const TLB_ITERS: usize = 524_288; // 524,288 strided page hops across 64 MiB (32 full passes)
    const TLB_STRIDE_PAGES: usize = 1009; // prime coprime to DENSE_PAGES (2^14)
    const TRIALS: usize = 5;

    const PROT_NONE: c_int = 0;
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_SHARED: c_int = 0x01;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_FIXED: c_int = 0x10;
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
    const RUSAGE_SELF: c_int = 0;

    #[repr(C)]
    #[derive(Default)]
    struct Timeval {
        tv_sec: c_long,
        tv_usec: c_long,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Rusage {
        ru_utime: Timeval,
        ru_stime: Timeval,
        ru_maxrss: c_long,
        ru_ixrss: c_long,
        ru_idrss: c_long,
        ru_isrss: c_long,
        ru_minflt: c_long,
        ru_majflt: c_long,
        ru_nswap: c_long,
        ru_inblock: c_long,
        ru_oublock: c_long,
        ru_msgsnd: c_long,
        ru_msgrcv: c_long,
        ru_nsignals: c_long,
        ru_nvcsw: c_long,
        ru_nivcsw: c_long,
    }

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
        fn __errno_location() -> *mut c_int;
    }

    fn last_errno() -> c_int {
        // SAFETY: `__errno_location` returns a valid thread-local pointer.
        unsafe { *__errno_location() }
    }

    fn minor_faults() -> i64 {
        let mut ru = Rusage::default();
        // SAFETY: `ru` is a valid writable `Rusage`.
        let rc = unsafe { getrusage(RUSAGE_SELF, &mut ru) };
        assert_eq!(rc, 0, "getrusage failed");
        ru.ru_minflt
    }

    #[derive(Copy, Clone, Debug, Default)]
    struct SmapsStats {
        rss_kb: u64,
        pss_kb: u64,
        anon_huge_kb: u64,
        shmem_pmd_kb: u64,
    }

    fn read_smaps_for_vma(pid_label: &str, base: usize) -> SmapsStats {
        let path = format!("/proc/{pid_label}/smaps");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let needle = format!("{base:x}-");
        let mut stats = SmapsStats::default();
        let mut in_vma = false;
        for line in text.lines() {
            let is_header = !line.starts_with(char::is_whitespace)
                && line.contains('-')
                && line.bytes().next().is_some_and(|b| b.is_ascii_hexdigit());
            if is_header {
                if in_vma {
                    break;
                }
                if line.starts_with(&needle) {
                    in_vma = true;
                }
                continue;
            }
            if !in_vma {
                continue;
            }
            let parse_kb = |prefix: &str| -> Option<u64> {
                line.strip_prefix(prefix)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            };
            if let Some(v) = parse_kb("Rss:") {
                stats.rss_kb = v;
            } else if let Some(v) = parse_kb("Pss:") {
                stats.pss_kb = v;
            } else if let Some(v) = parse_kb("AnonHugePages:") {
                stats.anon_huge_kb = v;
            } else if let Some(v) = parse_kb("ShmemPmdMapped:") {
                stats.shmem_pmd_kb = v;
            }
        }
        stats
    }

    fn mmap_aligned_2m_shared(len: usize, fd: c_int) -> usize {
        assert!(len.is_multiple_of(TWO_MIB));
        // SAFETY: Reserves `len + 2 MiB` virtual space, places `len` at a 2 MiB-aligned
        // interior offset with `MAP_FIXED`, and unmaps leading/trailing trim regions.
        unsafe {
            let raw = mmap(
                core::ptr::null_mut(),
                len + TWO_MIB,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(
                raw,
                MAP_FAILED,
                "reserve mmap failed: errno={}",
                last_errno()
            );
            let raw_addr = raw as usize;
            let aligned = raw_addr.next_multiple_of(TWO_MIB);
            let mapped = mmap(
                aligned as *mut c_void,
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_FIXED,
                fd,
                0,
            );
            assert_ne!(
                mapped,
                MAP_FAILED,
                "MAP_FIXED aligned mmap failed: errno={}",
                last_errno()
            );
            if aligned > raw_addr {
                munmap(raw, aligned - raw_addr);
            }
            let raw_end = raw_addr + len + TWO_MIB;
            let mapped_end = aligned + len;
            if raw_end > mapped_end {
                munmap(mapped_end as *mut c_void, raw_end - mapped_end);
            }
            aligned
        }
    }

    fn unmap_raw(base: usize, len: usize) {
        // SAFETY: Caller passes a valid `(base, len)` returned by `mmap`.
        let rc = unsafe { munmap(base as *mut c_void, len) };
        assert_eq!(rc, 0, "munmap failed: errno={}", last_errno());
    }

    fn dense_fill_pages(base: usize, len: usize, seed: u64) {
        let pages = len / PAGE;
        for p in 0..pages {
            let ptr = (base + p * PAGE) as *mut u64;
            // SAFETY: `p * PAGE + 8 <= len` inside a writable mapping.
            unsafe { ptr.write_volatile(seed.wrapping_add(p as u64)) };
        }
    }

    fn dense_memset(base: usize, len: usize, byte: u8) {
        // SAFETY: `[base, base + len)` is a live writable mapping.
        unsafe { core::ptr::write_bytes(base as *mut u8, byte, len) };
        core::hint::black_box(unsafe { (base as *const u8).read_volatile() });
    }

    fn tlb_strided_read(base: usize, pages: usize, iters: usize) -> u64 {
        debug_assert!(pages.is_power_of_two());
        let mask = pages - 1;
        let mut idx = 0usize;
        let mut acc = 0u64;
        for _ in 0..iters {
            idx = (idx + TLB_STRIDE_PAGES) & mask;
            let ptr = (base + idx * PAGE) as *const u64;
            // SAFETY: `idx < pages`, so `idx * PAGE + 8 <= pages * PAGE`.
            acc = acc.wrapping_add(unsafe { ptr.read_volatile() });
        }
        core::hint::black_box(acc)
    }

    fn seq_read_pages(base: usize, pages: usize) -> u64 {
        let mut acc = 0u64;
        for p in 0..pages {
            let ptr = (base + p * PAGE) as *const u64;
            // SAFETY: `p < pages`.
            acc = acc.wrapping_add(unsafe { ptr.read_volatile() });
        }
        core::hint::black_box(acc)
    }

    fn summarize_ms(samples: &[f64]) -> (f64, f64, f64) {
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let med = sorted[sorted.len() / 2];
        (med, sorted[0], sorted[sorted.len() - 1])
    }

    fn read_sysfs(path: &str) -> String {
        fs::read_to_string(path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| "N/A".to_owned())
    }

    fn print_env() {
        let host = LinuxHost::new();
        println!("=== hugepage_eval (#2885) ===");
        println!(
            "arch={} host_page_size={}",
            std::env::consts::ARCH,
            host.page_size()
        );
        println!(
            "thp.enabled={}",
            read_sysfs("/sys/kernel/mm/transparent_hugepage/enabled")
        );
        println!(
            "thp.shmem_enabled={}",
            read_sysfs("/sys/kernel/mm/transparent_hugepage/shmem_enabled")
        );
        println!(
            "thp.defrag={}",
            read_sysfs("/sys/kernel/mm/transparent_hugepage/defrag")
        );
        println!(
            "thp.2048kB={}",
            read_sysfs("/sys/kernel/mm/transparent_hugepage/hugepages-2048kB/enabled")
        );

        let guard = host.alloc_backing(PAGE).expect("guard alloc_backing");
        let slab = host.alloc_backing(DENSE_BYTES).expect("slab alloc_backing");
        println!(
            "alloc_backing_alignment_after_4k: guard={:#x} slab={:#x} slab_mod_2MiB={:#x}",
            guard.base,
            slab.base,
            slab.base % TWO_MIB
        );
        host.release_region(slab.id).expect("release slab");
        host.release_region(guard.id).expect("release guard");
    }

    #[derive(Default)]
    struct AnonSamples {
        fill_page_ms: Vec<f64>,
        memset_ms: Vec<f64>,
        collapse_ms: Vec<f64>,
        tlb_ms: Vec<f64>,
        dirty_ms: Vec<f64>,
        discard_ms: Vec<f64>,
        minflt: Vec<i64>,
        last_smaps: SmapsStats,
    }

    fn run_anon_eval() {
        println!(
            "\n=== Part A: Dense PrivateAnon via LinuxHost ({} MiB, {} trials, alternating) ===",
            DENSE_BYTES / (1024 * 1024),
            TRIALS
        );
        let host = LinuxHost::new();
        let mut s_def = AnonSamples::default();
        let mut s_hp = AnonSamples::default();
        let mut s_col = AnonSamples::default();
        let mut bm = vec![0u64; DENSE_PAGES.div_ceil(64)];

        for trial in 0..TRIALS {
            let order: [usize; 3] = match trial % 3 {
                0 => [0, 1, 2],
                1 => [1, 2, 0],
                _ => [2, 0, 1],
            };
            for &variant in &order {
                let reg = host.alloc_region(DENSE_BYTES).expect("alloc_region");
                if variant == 1 {
                    let advised = host
                        .advise_hugepage_subrange(reg.id, 0, reg.len)
                        .expect("advise_hugepage");
                    if trial == 0 {
                        println!("  anon_advise_hugepage advised={advised}");
                    }
                }

                let f0 = minor_faults();
                let t0 = Instant::now();
                dense_fill_pages(reg.base, reg.len, 0x100 + (variant * 100 + trial) as u64);
                let fill_ms = t0.elapsed().as_secs_f64() * 1e3;
                let f1 = minor_faults();

                let collapse_ms = if variant == 2 {
                    let tc = Instant::now();
                    let collapsed = host
                        .collapse_hugepage(reg.id, 0, reg.len)
                        .expect("collapse_hugepage");
                    let dt = tc.elapsed().as_secs_f64() * 1e3;
                    if trial == 0 {
                        println!("  anon_collapse_hugepage collapsed={collapsed}");
                    }
                    dt
                } else {
                    0.0
                };

                let t1 = Instant::now();
                dense_memset(reg.base, reg.len, 0x33 + variant as u8);
                let memset_ms = t1.elapsed().as_secs_f64() * 1e3;

                let smaps = read_smaps_for_vma("self", reg.base);

                let t2 = Instant::now();
                let _ = tlb_strided_read(reg.base, DENSE_PAGES, TLB_ITERS);
                let tlb_ms = t2.elapsed().as_secs_f64() * 1e3;

                let t3 = Instant::now();
                let dirty = host
                    .dirty_pages(reg.id, 0, DENSE_PAGES, &mut bm)
                    .expect("dirty_pages");
                let dirty_ms = t3.elapsed().as_secs_f64() * 1e3;
                assert_eq!(dirty, DENSE_PAGES, "variant {variant} dirty count");

                // Single 4 KiB page discard must split cleanly and preserve exact 4 KiB granularity.
                host.discard_pages(reg.id, 17, 1)
                    .expect("1-page discard inside anon");
                let dirty_minus_1 = host
                    .dirty_pages(reg.id, 0, DENSE_PAGES, &mut bm)
                    .expect("dirty after 1-page discard");
                assert_eq!(dirty_minus_1, DENSE_PAGES - 1);

                let t4 = Instant::now();
                host.discard_pages(reg.id, 0, DENSE_PAGES)
                    .expect("discard_pages");
                let discard_ms = t4.elapsed().as_secs_f64() * 1e3;
                let dirty_after = host
                    .dirty_pages(reg.id, 0, DENSE_PAGES, &mut bm)
                    .expect("dirty after discard");
                assert_eq!(dirty_after, 0);
                host.release_region(reg.id).expect("release");

                let slot = match variant {
                    0 => &mut s_def,
                    1 => &mut s_hp,
                    _ => &mut s_col,
                };
                slot.fill_page_ms.push(fill_ms);
                slot.memset_ms.push(memset_ms);
                slot.collapse_ms.push(collapse_ms);
                slot.tlb_ms.push(tlb_ms);
                slot.dirty_ms.push(dirty_ms);
                slot.discard_ms.push(discard_ms);
                slot.minflt.push(f1 - f0);
                slot.last_smaps = smaps;
            }
        }

        for (name, s) in [
            ("anon_default (NOHUGEPAGE)", &s_def),
            ("anon_advise_hugepage", &s_hp),
            ("anon_collapse_hugepage", &s_col),
        ] {
            let (fill_med, fill_lo, fill_hi) = summarize_ms(&s.fill_page_ms);
            let (ms_med, _, _) = summarize_ms(&s.memset_ms);
            let (col_med, _, _) = summarize_ms(&s.collapse_ms);
            let (tlb_med, tlb_lo, tlb_hi) = summarize_ms(&s.tlb_ms);
            let (dir_med, _, _) = summarize_ms(&s.dirty_ms);
            let (dis_med, _, _) = summarize_ms(&s.discard_ms);
            let mut flts = s.minflt.clone();
            flts.sort_unstable();
            println!(
                "  {name:<26} fill={fill_med:6.2}ms ({fill_lo:.2}..{fill_hi:.2}) memset={ms_med:5.2}ms collapse={col_med:5.2}ms tlb={tlb_med:5.2}ms ({tlb_lo:.2}..{tlb_hi:.2}) dirty={dir_med:5.2}ms discard={dis_med:5.2}ms minflt={} Rss={}kB AnonHuge={}kB",
                flts[flts.len() / 2],
                s.last_smaps.rss_kb,
                s.last_smaps.anon_huge_kb
            );
        }
    }

    #[derive(Default)]
    struct MemfdSamples {
        fill_ms: Vec<f64>,
        collapse_ms: Vec<f64>,
        stub_fault_ms: Vec<f64>,
        stub_tlb_ms: Vec<f64>,
        dirty_ms: Vec<f64>,
        fill_minflt: Vec<i64>,
        stub_minflt: Vec<i64>,
        last_warden_smaps: SmapsStats,
        last_stub_smaps: SmapsStats,
    }

    fn run_memfd_eval() {
        println!(
            "\n=== Part B: Dense SharedMemfd via LinuxHost ({} MiB, {} trials, alternating) ===",
            DENSE_BYTES / (1024 * 1024),
            TRIALS
        );
        let host = LinuxHost::new();
        let mut bm = vec![0u64; DENSE_PAGES.div_ceil(64)];
        let mut s_def = MemfdSamples::default();
        let mut s_hp = MemfdSamples::default();
        let mut s_col = MemfdSamples::default();

        // Keep a 4 KiB guard region mapped to verify 2 MiB alignment persists under VA fragmentation.
        let guard = host.alloc_backing(PAGE).expect("guard");

        for trial in 0..TRIALS {
            let order: [usize; 3] = match trial % 3 {
                0 => [0, 1, 2],
                1 => [1, 2, 0],
                _ => [2, 0, 1],
            };
            for &variant in &order {
                let reg = host.alloc_backing(DENSE_BYTES).expect("alloc_backing");
                let (dup_fd, _) = host
                    .registry()
                    .dup_backing_fd(reg.id)
                    .expect("dup_backing_fd");

                if variant == 1 {
                    let advised = host
                        .advise_hugepage_subrange(reg.id, 0, reg.len)
                        .expect("advise_hugepage");
                    if trial == 0 {
                        println!("  memfd_advise_hugepage advised={advised}");
                    }
                }

                let f0 = minor_faults();
                let t0 = Instant::now();
                dense_fill_pages(reg.base, reg.len, 0x1000 + (variant * 100 + trial) as u64);
                let fill_ms = t0.elapsed().as_secs_f64() * 1e3;
                let f1 = minor_faults();

                let collapse_ms = if variant == 2 {
                    let tc = Instant::now();
                    let collapsed = host
                        .collapse_hugepage(reg.id, 0, reg.len)
                        .expect("collapse_hugepage");
                    let dt = tc.elapsed().as_secs_f64() * 1e3;
                    if trial == 0 {
                        println!(
                            "  memfd_collapse_hugepage collapsed={collapsed} (reg_base_mod2M={:#x})",
                            reg.base % TWO_MIB
                        );
                    }
                    dt
                } else {
                    0.0
                };
                let w_smaps = read_smaps_for_vma("self", reg.base);

                let stub_base = mmap_aligned_2m_shared(DENSE_BYTES, dup_fd.as_raw_fd());
                let sf0 = minor_faults();
                let ts0 = Instant::now();
                let _ = seq_read_pages(stub_base, DENSE_PAGES);
                let stub_fault_ms = ts0.elapsed().as_secs_f64() * 1e3;
                let sf1 = minor_faults();
                let st_smaps = read_smaps_for_vma("self", stub_base);

                let ts1 = Instant::now();
                let _ = tlb_strided_read(stub_base, DENSE_PAGES, TLB_ITERS);
                let stub_tlb_ms = ts1.elapsed().as_secs_f64() * 1e3;

                let td = Instant::now();
                let dirty = host
                    .dirty_pages(reg.id, 0, DENSE_PAGES, &mut bm)
                    .expect("dirty_pages");
                let dirty_ms = td.elapsed().as_secs_f64() * 1e3;
                assert_eq!(dirty, DENSE_PAGES);

                // Single 4 KiB page punch-hole must split cleanly and preserve 4 KiB granularity.
                host.discard_pages(reg.id, 17, 1)
                    .expect("1-page discard on memfd");
                let dirty_minus_1 = host
                    .dirty_pages(reg.id, 0, DENSE_PAGES, &mut bm)
                    .expect("dirty after 1-page punch");
                assert_eq!(dirty_minus_1, DENSE_PAGES - 1);

                unmap_raw(stub_base, DENSE_BYTES);
                drop(dup_fd);
                host.release_region(reg.id).expect("release");

                let slot = match variant {
                    0 => &mut s_def,
                    1 => &mut s_hp,
                    _ => &mut s_col,
                };
                slot.fill_ms.push(fill_ms);
                slot.collapse_ms.push(collapse_ms);
                slot.stub_fault_ms.push(stub_fault_ms);
                slot.stub_tlb_ms.push(stub_tlb_ms);
                slot.dirty_ms.push(dirty_ms);
                slot.fill_minflt.push(f1 - f0);
                slot.stub_minflt.push(sf1 - sf0);
                slot.last_warden_smaps = w_smaps;
                slot.last_stub_smaps = st_smaps;
            }
        }

        host.release_region(guard.id).expect("release guard");

        for (name, s) in [
            ("memfd_default", &s_def),
            ("memfd_advise_hugepage", &s_hp),
            ("memfd_collapse_hugepage", &s_col),
        ] {
            let (fill_med, fill_lo, fill_hi) = summarize_ms(&s.fill_ms);
            let (col_med, col_lo, col_hi) = summarize_ms(&s.collapse_ms);
            let (sf_med, sf_lo, sf_hi) = summarize_ms(&s.stub_fault_ms);
            let (tlb_med, tlb_lo, tlb_hi) = summarize_ms(&s.stub_tlb_ms);
            let (dir_med, _, _) = summarize_ms(&s.dirty_ms);
            let mut fflts = s.fill_minflt.clone();
            fflts.sort_unstable();
            let mut sflts = s.stub_minflt.clone();
            sflts.sort_unstable();
            println!(
                "  {name:<24} fill={fill_med:5.2}ms ({fill_lo:.2}..{fill_hi:.2}) collapse={col_med:5.2}ms ({col_lo:.2}..{col_hi:.2}) 2nd_fault={sf_med:5.2}ms ({sf_lo:.2}..{sf_hi:.2}) 2nd_tlb={tlb_med:5.2}ms ({tlb_lo:.2}..{tlb_hi:.2}) dirty={dir_med:5.2}ms flt={}/{} w_pmd={}kB 2nd_pmd={}kB",
                fflts[fflts.len() / 2],
                sflts[sflts.len() / 2],
                s.last_warden_smaps.shmem_pmd_kb,
                s.last_stub_smaps.shmem_pmd_kb
            );
        }
    }

    fn run_sparse_guard() {
        println!(
            "\n=== Part C: Sparse Small-Sandbox Density & CoW Guard ({} MiB, {} sparse 4 KiB touches) ===",
            SPARSE_BYTES / (1024 * 1024),
            SPARSE_TOUCHES
        );
        let host = LinuxHost::new();
        let mut bm = vec![0u64; SPARSE_PAGES.div_ceil(64)];
        let stride_pages = SPARSE_PAGES / SPARSE_TOUCHES;

        let touch_sparse = |base: usize| {
            for i in 0..SPARSE_TOUCHES {
                let ptr = (base + i * stride_pages * PAGE) as *mut u8;
                // SAFETY: `i * stride_pages * PAGE < SPARSE_BYTES`.
                unsafe { ptr.write_volatile(0xA5) };
            }
        };

        // 1. Default `alloc_region` (`MADV_NOHUGEPAGE`).
        let r_anon = host.alloc_region(SPARSE_BYTES).expect("alloc_region");
        touch_sparse(r_anon.base);
        let d_anon = host
            .dirty_pages(r_anon.id, 0, SPARSE_PAGES, &mut bm)
            .expect("dirty");
        let sm_anon = read_smaps_for_vma("self", r_anon.base);
        assert_eq!(
            d_anon, SPARSE_TOUCHES,
            "sparse anon_default must stay 4 KiB"
        );
        assert_eq!(
            sm_anon.anon_huge_kb, 0,
            "sparse anon_default must have 0 AnonHugePages"
        );
        println!(
            "  sparse_anon_default      dirty={d_anon:<5} Rss={:<6}kB Pss={:<6}kB AnonHuge={}kB",
            sm_anon.rss_kb, sm_anon.pss_kb, sm_anon.anon_huge_kb
        );
        host.release_region(r_anon.id).expect("release");

        // 2. Opt-in `advise_hugepage` on sparse PrivateAnon (shows why opt-in is mandatory!).
        let r_anon_hp = host.alloc_region(SPARSE_BYTES).expect("alloc_region");
        let _ = host
            .advise_hugepage_subrange(r_anon_hp.id, 0, r_anon_hp.len)
            .expect("advise_hugepage");
        touch_sparse(r_anon_hp.base);
        let d_anon_hp = host
            .dirty_pages(r_anon_hp.id, 0, SPARSE_PAGES, &mut bm)
            .expect("dirty");
        let sm_hp = read_smaps_for_vma("self", r_anon_hp.base);
        println!(
            "  sparse_anon_HUGEPAGE     dirty={d_anon_hp:<5} Rss={:<6}kB Pss={:<6}kB AnonHuge={}kB (proves why default stays NOHUGEPAGE)",
            sm_hp.rss_kb, sm_hp.pss_kb, sm_hp.anon_huge_kb
        );
        host.release_region(r_anon_hp.id).expect("release");

        // 3. Default `alloc_backing` (`SharedMemfd`).
        let r_memfd = host.alloc_backing(SPARSE_BYTES).expect("alloc_backing");
        touch_sparse(r_memfd.base);
        let d_memfd = host
            .dirty_pages(r_memfd.id, 0, SPARSE_PAGES, &mut bm)
            .expect("dirty");
        let sm_memfd = read_smaps_for_vma("self", r_memfd.base);
        assert_eq!(
            d_memfd, SPARSE_TOUCHES,
            "sparse memfd_default must stay 4 KiB"
        );
        println!(
            "  sparse_memfd_default     dirty={d_memfd:<5} Rss={:<6}kB Pss={:<6}kB ShmemPmd={}kB",
            sm_memfd.rss_kb, sm_memfd.pss_kb, sm_memfd.shmem_pmd_kb
        );
        host.release_region(r_memfd.id).expect("release");

        // 4. Default `map_readonly_private` (`PrivateFile` CoW).
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        tmp.as_file().set_len(SPARSE_BYTES as u64).expect("set_len");
        tmp.write_all(&[0x5A; PAGE]).expect("write");
        tmp.flush().expect("flush");
        let src_id = host
            .register_readonly_path(tmp.path())
            .expect("register_readonly_path");
        let r_file: HostRegion = host
            .map_readonly_private(src_id, 0, SPARSE_BYTES)
            .expect("map_readonly_private");
        touch_sparse(r_file.base);
        let d_file = host
            .dirty_pages(r_file.id, 0, SPARSE_PAGES, &mut bm)
            .expect("dirty");
        let sm_file = read_smaps_for_vma("self", r_file.base);
        assert_eq!(
            d_file, SPARSE_TOUCHES,
            "sparse privfile CoW must stay 4 KiB"
        );
        assert_eq!(
            sm_file.anon_huge_kb, 0,
            "sparse privfile must have 0 AnonHugePages"
        );
        println!(
            "  sparse_privfile_default  dirty={d_file:<5} Rss={:<6}kB Pss={:<6}kB AnonHuge={}kB",
            sm_file.rss_kb, sm_file.pss_kb, sm_file.anon_huge_kb
        );
        host.release_region(r_file.id).expect("release");
        host.unregister_source(src_id).expect("unregister");
    }

    #[cfg(target_arch = "aarch64")]
    fn run_arm64_systrap_eval() {
        use rvisor_kernel_arch::Regs;
        use rvisor_kernel_core::{
            Exit, ExtentRun, GuestRange, MapSource, Platform, Prot, VcpuConfig,
        };
        use rvisor_kernel_platform::SeccompTrapPlatform;

        println!(
            "\n=== Part D: Real arm64 SeccompTrapPlatform Guest ({} MiB at 2 MiB-aligned VA, {} trials) ===",
            DENSE_BYTES / (1024 * 1024),
            TRIALS
        );

        // Verified via GNU `as` + `objdump -d` on aarch64 Linux (zero relocations):
        // seq_write_loop: x0=base, x1=pages, x2=val -> writes [x0] += 4096, exits via SYS_getpid (172).
        const SEQ_WRITE_LOOP: [u32; 6] = [
            0xf900_0002, // str  x2, [x0]
            0x9140_0400, // add  x0, x0, #0x1000
            0xf100_0421, // subs x1, x1, #1
            0x54ff_ffa1, // b.ne -12
            0xd280_1588, // mov  x8, #172
            0xd400_0001, // svc  #0
        ];
        // tlb_read_loop: x0=base, x1=iters, x2=mask, x3=idx, x4=stride, x5=acc -> exits via SYS_getpid.
        const TLB_READ_LOOP: [u32; 9] = [
            0x8b04_0063, // add  x3, x3, x4
            0x8a02_0063, // and  x3, x3, x2
            0xd374_cc66, // lsl  x6, x3, #12
            0xf866_6807, // ldr  x7, [x0, x6]
            0x8b07_00a5, // add  x5, x5, x7
            0xf100_0421, // subs x1, x1, #1
            0x54ff_ff41, // b.ne -24
            0xd280_1588, // mov  x8, #172
            0xd400_0001, // svc  #0
        ];

        const CODE_VA: u64 = 0x0000_0000_0040_0000;
        const DATA_VA: u64 = 0x0000_0001_0000_0000; // 2 MiB-aligned guest VA
        const STUBS_PER_SLAB: usize = 3; // measures 1st-stub + multi-stub break-even (warm pool / clone)

        let host = LinuxHost::new();
        let platform = SeccompTrapPlatform::with_registry(host.registry())
            .expect("SeccompTrapPlatform::with_registry");
        let vcpu = platform.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        for (i, &w) in SEQ_WRITE_LOOP.iter().enumerate() {
            // SAFETY: `code_reg.base` is 4 KiB writable.
            unsafe { (code_reg.base as *mut u32).add(i).write_volatile(w) };
        }
        let tlb_off_words = 16usize;
        for (i, &w) in TLB_READ_LOOP.iter().enumerate() {
            // SAFETY: `tlb_off_words + 9 < 1024`.
            unsafe {
                (code_reg.base as *mut u32)
                    .add(tlb_off_words + i)
                    .write_volatile(w)
            };
        }

        let mut def_fault_ms = Vec::new();
        let mut def_tlb_ms = Vec::new();
        let mut def_write_ms = Vec::new();
        let mut def_total3_ms = Vec::new();
        let mut def_pmd_kb = 0u64;

        let mut col_collapse_ms = Vec::new();
        let mut col_fault_ms = Vec::new();
        let mut col_tlb_ms = Vec::new();
        let mut col_write_ms = Vec::new();
        let mut col_total3_ms = Vec::new();
        let mut col_pmd_kb = 0u64;

        for trial in 0..TRIALS {
            let order = if trial % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            for &do_collapse in &order {
                let data_reg = host.alloc_backing(DENSE_BYTES).expect("alloc data");
                dense_fill_pages(data_reg.base, data_reg.len, 0x7000 + trial as u64);

                let mut collapse_ms = 0.0;
                if do_collapse {
                    let tc = Instant::now();
                    let collapsed = host
                        .collapse_hugepage(data_reg.id, 0, data_reg.len)
                        .expect("collapse_hugepage");
                    collapse_ms = tc.elapsed().as_secs_f64() * 1e3;
                    assert!(
                        collapsed,
                        "collapse_hugepage should succeed on 2 MiB-aligned memfd"
                    );
                }

                let mut sum_fault = 0.0;
                let mut sum_write = 0.0;
                let mut first_fault = 0.0;
                let mut first_tlb = 0.0;
                let mut first_write = 0.0;
                let mut last_pmd_kb = 0u64;

                for stub_idx in 0..STUBS_PER_SLAB {
                    let space = platform.new_address_space().expect("new_address_space");
                    platform
                        .map(
                            space,
                            GuestRange::new(CODE_VA, PAGE as u64),
                            MapSource::Extents(ExtentRun {
                                region: code_reg.id,
                                offset: 0,
                                len: PAGE as u64,
                            }),
                            Prot::READ.union(Prot::EXEC),
                        )
                        .expect("map code");
                    platform
                        .map(
                            space,
                            GuestRange::new(DATA_VA, DENSE_BYTES as u64),
                            MapSource::Extents(ExtentRun {
                                region: data_reg.id,
                                offset: 0,
                                len: DENSE_BYTES as u64,
                            }),
                            Prot::READ.union(Prot::WRITE),
                        )
                        .expect("map data");

                    // 1. Sequential read pass (faults mapping into stub).
                    let mut regs = Regs::default();
                    regs.pt.pc = CODE_VA + (tlb_off_words * 4) as u64;
                    regs.pt.x[0] = DATA_VA;
                    regs.pt.x[1] = DENSE_PAGES as u64;
                    regs.pt.x[2] = (DENSE_PAGES - 1) as u64;
                    regs.pt.x[3] = 0;
                    regs.pt.x[4] = 1;
                    regs.pt.x[5] = 0;
                    let tf = Instant::now();
                    let exit = platform.run(vcpu, space, &mut regs).expect("run fault");
                    let fault_ms = tf.elapsed().as_secs_f64() * 1e3;
                    assert!(matches!(exit, Exit::Syscall));

                    let stub_pid = platform.stub_pid(space).expect("stub_pid");
                    let stub_smaps = read_smaps_for_vma(&stub_pid.to_string(), DATA_VA as usize);
                    last_pmd_kb = stub_smaps.shmem_pmd_kb;

                    // 2. Warm strided TLB read pass on stub 0.
                    if stub_idx == 0 {
                        regs.pt.pc = CODE_VA + (tlb_off_words * 4) as u64;
                        regs.pt.x[0] = DATA_VA;
                        regs.pt.x[1] = TLB_ITERS as u64;
                        regs.pt.x[2] = (DENSE_PAGES - 1) as u64;
                        regs.pt.x[3] = 0;
                        regs.pt.x[4] = TLB_STRIDE_PAGES as u64;
                        regs.pt.x[5] = 0;
                        let tt = Instant::now();
                        let exit = platform.run(vcpu, space, &mut regs).expect("run tlb");
                        first_tlb = tt.elapsed().as_secs_f64() * 1e3;
                        assert!(matches!(exit, Exit::Syscall));
                    }

                    // 3. Guest sequential write pass (measures `page_mkwrite` vs 2 MiB PMD write).
                    regs.pt.pc = CODE_VA;
                    regs.pt.x[0] = DATA_VA;
                    regs.pt.x[1] = DENSE_PAGES as u64;
                    regs.pt.x[2] = 0xCAFE_BABE;
                    let tw = Instant::now();
                    let exit = platform.run(vcpu, space, &mut regs).expect("run write");
                    let write_ms = tw.elapsed().as_secs_f64() * 1e3;
                    assert!(matches!(exit, Exit::Syscall));

                    if stub_idx == 0 {
                        first_fault = fault_ms;
                        first_write = write_ms;
                    }
                    sum_fault += fault_ms;
                    sum_write += write_ms;

                    platform
                        .destroy_address_space(space)
                        .expect("destroy_address_space");
                }

                host.release_region(data_reg.id).expect("release data");

                if do_collapse {
                    col_collapse_ms.push(collapse_ms);
                    col_fault_ms.push(first_fault);
                    col_tlb_ms.push(first_tlb);
                    col_write_ms.push(first_write);
                    col_total3_ms.push(collapse_ms + sum_fault + sum_write);
                    col_pmd_kb = last_pmd_kb;
                } else {
                    def_fault_ms.push(first_fault);
                    def_tlb_ms.push(first_tlb);
                    def_write_ms.push(first_write);
                    def_total3_ms.push(sum_fault + sum_write);
                    def_pmd_kb = last_pmd_kb;
                }
            }
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        host.release_region(code_reg.id).expect("release code");

        let (df, df_lo, df_hi) = summarize_ms(&def_fault_ms);
        let (dt, dt_lo, dt_hi) = summarize_ms(&def_tlb_ms);
        let (dw, dw_lo, dw_hi) = summarize_ms(&def_write_ms);
        let (d3, d3_lo, d3_hi) = summarize_ms(&def_total3_ms);
        println!(
            "  systrap_default   collapse= 0.00ms            1st_fault={df:5.2}ms ({df_lo:.2}..{df_hi:.2}) 1st_tlb={dt:5.2}ms ({dt_lo:.2}..{dt_hi:.2}) 1st_write={dw:5.2}ms ({dw_lo:.2}..{dw_hi:.2}) 3stub_total={d3:5.2}ms ({d3_lo:.2}..{d3_hi:.2}) stub_pmd={def_pmd_kb}kB"
        );
        let (cc, cc_lo, cc_hi) = summarize_ms(&col_collapse_ms);
        let (cf, cf_lo, cf_hi) = summarize_ms(&col_fault_ms);
        let (ct, ct_lo, ct_hi) = summarize_ms(&col_tlb_ms);
        let (cw, cw_lo, cw_hi) = summarize_ms(&col_write_ms);
        let (c3, c3_lo, c3_hi) = summarize_ms(&col_total3_ms);
        println!(
            "  systrap_collapse  collapse={cc:5.2}ms ({cc_lo:.2}..{cc_hi:.2}) 1st_fault={cf:5.2}ms ({cf_lo:.2}..{cf_hi:.2}) 1st_tlb={ct:5.2}ms ({ct_lo:.2}..{ct_hi:.2}) 1st_write={cw:5.2}ms ({cw_lo:.2}..{cw_hi:.2}) 3stub_total={c3:5.2}ms ({c3_lo:.2}..{c3_hi:.2}) stub_pmd={col_pmd_kb}kB"
        );
    }

    pub fn run() {
        print_env();
        run_anon_eval();
        run_memfd_eval();
        run_sparse_guard();
        #[cfg(target_arch = "aarch64")]
        run_arm64_systrap_eval();
    }
}
