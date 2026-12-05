//! Evaluation benchmark for selective 2 MiB transparent hugepages (`MADV_HUGEPAGE`
//! and `MADV_COLLAPSE`) on large known-dense slabs vs default 4 KiB mappings.
//!
//! Compares in a single run on the same host (3 rounds, reporting median and
//! min..max spread):
//! 1. Dense `PrivateAnon` (64 MiB, 256 MiB): `alloc_region` (`MADV_NOHUGEPAGE`)
//!    vs `alloc_dense_region` (`MADV_HUGEPAGE`) vs `alloc_dense_region` +
//!    `collapse_hugepages`.
//! 2. Dense `SharedMemfd` (64 MiB, 256 MiB): `alloc_backing` (default) vs
//!    `alloc_dense_backing` (`MADV_HUGEPAGE`) vs `alloc_dense_backing` +
//!    `collapse_hugepages`.
//! 3. Sparse small-sandbox check (64 MiB reservation, 16 scattered 4 KiB page
//!    touches): `alloc_region` (`MADV_NOHUGEPAGE`) vs `alloc_dense_region`
//!    (`MADV_HUGEPAGE`).
//! 4. KVM `GuestRam` (64 MiB, 256 MiB, x86-64 when `/dev/kvm` is available):
//!    `GuestRam::reserve` vs `GuestRam::reserve_dense` vs `reserve_dense` +
//!    `collapse_hugepages`.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench hugepage_slabs`

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("hugepage_slabs benchmark requires Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux_bench::run();
}

#[cfg(target_os = "linux")]
mod linux_bench {
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, HugepageAdvice, LinuxHost};

    const PAGE: usize = 4096;
    const ROUNDS: usize = 3;
    const RANDOM_ACCESSES: usize = 2_000_000;
    const SIZES_MIB: [usize; 2] = [64, 256];

    #[derive(Copy, Clone, Default)]
    struct SmapsStats {
        rss_kib: u64,
        pss_kib: u64,
        anon_huge_kib: u64,
        shmem_pmd_kib: u64,
    }

    #[derive(Copy, Clone)]
    struct Stats3([f64; ROUNDS]);

    impl Stats3 {
        fn new(values: [f64; ROUNDS]) -> Self {
            let mut sorted = values;
            sorted.sort_by(|a, b| a.total_cmp(b));
            Self(sorted)
        }

        fn median(self) -> f64 {
            self.0[1]
        }

        fn min(self) -> f64 {
            self.0[0]
        }

        fn max(self) -> f64 {
            self.0[2]
        }
    }

    fn read_sysfs(path: &str) -> String {
        std::fs::read_to_string(path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "<unavailable>".to_string())
    }

    fn parse_kib_field(line: &str, prefix: &str) -> Option<u64> {
        let rest = line.strip_prefix(prefix)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    }

    /// Sum `/proc/self/smaps` accounting for all VMAs overlapping `[base, base + len)`.
    fn smaps_stats_for_range(base: usize, len: usize) -> SmapsStats {
        let end_target = base.saturating_add(len);
        let Ok(content) = std::fs::read_to_string("/proc/self/smaps") else {
            return SmapsStats::default();
        };
        let mut stats = SmapsStats::default();
        let mut overlapping = false;

        for line in content.lines() {
            if let Some((start_hex, end_hex)) = line
                .split_whitespace()
                .next()
                .and_then(|tok| tok.split_once('-'))
                && let (Ok(vma_start), Ok(vma_end)) = (
                    usize::from_str_radix(start_hex, 16),
                    usize::from_str_radix(end_hex, 16),
                )
            {
                overlapping = vma_start < end_target && vma_end > base;
                continue;
            }
            if !overlapping {
                continue;
            }
            if let Some(v) = parse_kib_field(line, "Rss:") {
                stats.rss_kib += v;
            } else if let Some(v) = parse_kib_field(line, "Pss:") {
                stats.pss_kib += v;
            } else if let Some(v) = parse_kib_field(line, "AnonHugePages:") {
                stats.anon_huge_kib += v;
            } else if let Some(v) = parse_kib_field(line, "ShmemPmdMapped:") {
                stats.shmem_pmd_kib += v;
            }
        }
        stats
    }

    /// Touch every 4 KiB page sequentially with a volatile 8-byte write.
    /// Returns elapsed milliseconds.
    fn bench_dense_fill(base: usize, len: usize) -> f64 {
        let pages = len / PAGE;
        let t0 = Instant::now();
        for p in 0..pages {
            // SAFETY: `p * PAGE + 8 <= len` for all `p < len / PAGE`.
            unsafe {
                core::ptr::write_volatile(
                    (base + p * PAGE) as *mut u64,
                    (p as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15),
                );
            }
        }
        t0.elapsed().as_secs_f64() * 1e3
    }

    /// Perform `RANDOM_ACCESSES` random 4 KiB-stride volatile reads to measure
    /// dTLB miss pressure. Returns nanoseconds per access.
    fn bench_random_4k_reads(base: usize, len: usize) -> f64 {
        let pages = len / PAGE;
        debug_assert!(pages.is_power_of_two());
        let mask = pages - 1;
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut acc = 0u64;

        let t0 = Instant::now();
        for _ in 0..RANDOM_ACCESSES {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let idx = (state.wrapping_mul(0x2545_f491_4f6c_dd1d) as usize) & mask;
            // SAFETY: `idx * PAGE + 8 <= len` because `idx < len / PAGE`.
            let v = unsafe { core::ptr::read_volatile((base + idx * PAGE) as *const u64) };
            acc = acc.wrapping_add(v);
        }
        black_box(acc);
        t0.elapsed().as_secs_f64() * 1e9 / RANDOM_ACCESSES as f64
    }

    #[derive(Copy, Clone)]
    enum RegionVariant {
        Default4k,
        DenseHugepage,
        DenseCollapse,
    }

    impl RegionVariant {
        fn label(self) -> &'static str {
            match self {
                Self::Default4k => "default_4k",
                Self::DenseHugepage => "dense_madv_hugepage",
                Self::DenseCollapse => "dense_madv_collapse",
            }
        }
    }

    fn bench_private_anon(host: &LinuxHost) {
        println!("\n=== (a) Dense PrivateAnon (64 MiB, 256 MiB; {ROUNDS} rounds) ===");
        for mib in SIZES_MIB {
            let bytes = mib * 1024 * 1024;
            let pages = bytes / PAGE;
            let mut bitmap = vec![0u64; pages.div_ceil(64)];

            for variant in [
                RegionVariant::Default4k,
                RegionVariant::DenseHugepage,
                RegionVariant::DenseCollapse,
            ] {
                let mut fill_ms = [0.0f64; ROUNDS];
                let mut collapse_ms = [0.0f64; ROUNDS];
                let mut rand_ns = [0.0f64; ROUNDS];
                let mut dirty_us = [0.0f64; ROUNDS];
                let mut last_smaps = SmapsStats::default();
                let mut last_dirty_count = 0usize;
                let mut collapse_note = "";

                for r in 0..ROUNDS {
                    let region = match variant {
                        RegionVariant::Default4k => host.alloc_region(bytes).expect("alloc_region"),
                        RegionVariant::DenseHugepage | RegionVariant::DenseCollapse => {
                            host.alloc_dense_region(bytes).expect("alloc_dense_region")
                        }
                    };

                    fill_ms[r] = bench_dense_fill(region.base, bytes);

                    if matches!(variant, RegionVariant::DenseCollapse) {
                        let tc = Instant::now();
                        match host.collapse_hugepages(region.id, 0, bytes) {
                            Ok(HugepageAdvice::Collapsed) => {
                                collapse_ms[r] = tc.elapsed().as_secs_f64() * 1e3;
                            }
                            Ok(other) => {
                                collapse_note = match other {
                                    HugepageAdvice::Unsupported => " [collapse:unsupported]",
                                    HugepageAdvice::Unaligned => " [collapse:unaligned]",
                                    _ => "",
                                };
                            }
                            Err(_) => {
                                collapse_note = " [collapse:err]";
                            }
                        }
                    }

                    rand_ns[r] = bench_random_4k_reads(region.base, bytes);
                    last_smaps = smaps_stats_for_range(region.base, bytes);

                    let td = Instant::now();
                    let dirty = host
                        .dirty_pages(region.id, 0, pages, &mut bitmap)
                        .expect("dirty_pages");
                    dirty_us[r] = td.elapsed().as_secs_f64() * 1e6;
                    assert_eq!(dirty, pages, "dense PrivateAnon dirty count mismatch");
                    last_dirty_count = dirty;

                    host.release_region(region.id).expect("release_region");
                }

                let f = Stats3::new(fill_ms);
                let gib_s = (bytes as f64 / (1024.0 * 1024.0 * 1024.0)) / (f.median() / 1e3);
                let rn = Stats3::new(rand_ns);
                let du = Stats3::new(dirty_us);
                let extra = if matches!(variant, RegionVariant::DenseCollapse) {
                    let cm = Stats3::new(collapse_ms);
                    format!(" | collapse={:.2}ms{collapse_note}", cm.median())
                } else {
                    String::new()
                };
                println!(
                    "{mib:3} MiB | {:19} | fill={:6.2}ms [{:5.2}..{:5.2}] ({:5.2} GiB/s) | rand4k={:5.2}ns [{:4.2}..{:4.2}] | Rss={:6}K Pss={:6}K AnonHuge={:6}K | dirty={:6.1}us [{:5.1}..{:5.1}] (n={last_dirty_count}){extra}",
                    variant.label(),
                    f.median(),
                    f.min(),
                    f.max(),
                    gib_s,
                    rn.median(),
                    rn.min(),
                    rn.max(),
                    last_smaps.rss_kib,
                    last_smaps.pss_kib,
                    last_smaps.anon_huge_kib,
                    du.median(),
                    du.min(),
                    du.max(),
                );
            }
        }
    }

    fn bench_shared_memfd(host: &LinuxHost) {
        println!("\n=== (b) Dense SharedMemfd (64 MiB, 256 MiB; {ROUNDS} rounds) ===");
        for mib in SIZES_MIB {
            let bytes = mib * 1024 * 1024;
            let pages = bytes / PAGE;
            let mut bitmap = vec![0u64; pages.div_ceil(64)];

            for variant in [
                RegionVariant::Default4k,
                RegionVariant::DenseHugepage,
                RegionVariant::DenseCollapse,
            ] {
                let mut fill_ms = [0.0f64; ROUNDS];
                let mut collapse_ms = [0.0f64; ROUNDS];
                let mut rand_ns = [0.0f64; ROUNDS];
                let mut dirty_us = [0.0f64; ROUNDS];
                let mut last_smaps = SmapsStats::default();
                let mut last_dirty_count = 0usize;
                let mut collapse_note = "";

                for r in 0..ROUNDS {
                    let region = match variant {
                        RegionVariant::Default4k => {
                            host.alloc_backing(bytes).expect("alloc_backing")
                        }
                        RegionVariant::DenseHugepage | RegionVariant::DenseCollapse => host
                            .alloc_dense_backing(bytes)
                            .expect("alloc_dense_backing"),
                    };

                    fill_ms[r] = bench_dense_fill(region.base, bytes);

                    if matches!(variant, RegionVariant::DenseCollapse) {
                        let tc = Instant::now();
                        match host.collapse_hugepages(region.id, 0, bytes) {
                            Ok(HugepageAdvice::Collapsed) => {
                                collapse_ms[r] = tc.elapsed().as_secs_f64() * 1e3;
                            }
                            Ok(other) => {
                                collapse_note = match other {
                                    HugepageAdvice::Unsupported => " [collapse:unsupported]",
                                    HugepageAdvice::Unaligned => " [collapse:unaligned]",
                                    _ => "",
                                };
                            }
                            Err(_) => {
                                collapse_note = " [collapse:err]";
                            }
                        }
                    }

                    rand_ns[r] = bench_random_4k_reads(region.base, bytes);
                    last_smaps = smaps_stats_for_range(region.base, bytes);

                    let td = Instant::now();
                    let dirty = host
                        .dirty_pages(region.id, 0, pages, &mut bitmap)
                        .expect("dirty_pages");
                    dirty_us[r] = td.elapsed().as_secs_f64() * 1e6;
                    assert_eq!(dirty, pages, "dense SharedMemfd dirty count mismatch");
                    last_dirty_count = dirty;

                    host.release_region(region.id).expect("release_region");
                }

                let f = Stats3::new(fill_ms);
                let gib_s = (bytes as f64 / (1024.0 * 1024.0 * 1024.0)) / (f.median() / 1e3);
                let rn = Stats3::new(rand_ns);
                let du = Stats3::new(dirty_us);
                let extra = if matches!(variant, RegionVariant::DenseCollapse) {
                    let cm = Stats3::new(collapse_ms);
                    format!(" | collapse={:.2}ms{collapse_note}", cm.median())
                } else {
                    String::new()
                };
                println!(
                    "{mib:3} MiB | {:19} | fill={:6.2}ms [{:5.2}..{:5.2}] ({:5.2} GiB/s) | rand4k={:5.2}ns [{:4.2}..{:4.2}] | Rss={:6}K Pss={:6}K ShmemPmd={:6}K | dirty={:6.1}us [{:5.1}..{:5.1}] (n={last_dirty_count}){extra}",
                    variant.label(),
                    f.median(),
                    f.min(),
                    f.max(),
                    gib_s,
                    rn.median(),
                    rn.min(),
                    rn.max(),
                    last_smaps.rss_kib,
                    last_smaps.pss_kib,
                    last_smaps.shmem_pmd_kib,
                    du.median(),
                    du.min(),
                    du.max(),
                );
            }
        }
    }

    fn bench_sparse_sandbox(host: &LinuxHost) {
        println!(
            "\n=== (c) Sparse small-sandbox check (64 MiB reserve, 16 scattered 4 KiB touches) ==="
        );
        let bytes = 64 * 1024 * 1024;
        let pages = bytes / PAGE;
        let mut bitmap = vec![0u64; pages.div_ceil(64)];
        const TOUCHES: usize = 16;
        // Touch 16 pages spaced 4 MiB apart so each lands in a distinct 2 MiB THP slot.
        let stride_pages = (4 * 1024 * 1024) / PAGE;

        for (label, dense) in [
            ("alloc_region (NOHUGEPAGE)", false),
            ("alloc_dense_region (HUGEPAGE)", true),
        ] {
            let region = if dense {
                host.alloc_dense_region(bytes).expect("alloc_dense_region")
            } else {
                host.alloc_region(bytes).expect("alloc_region")
            };

            for i in 0..TOUCHES {
                let off = i * stride_pages * PAGE;
                // SAFETY: `off < bytes`.
                unsafe {
                    core::ptr::write_volatile((region.base + off) as *mut u8, 0xA5);
                }
            }

            let smaps = smaps_stats_for_range(region.base, bytes);
            let dirty = host
                .dirty_pages(region.id, 0, pages, &mut bitmap)
                .expect("dirty_pages sparse");
            println!(
                "{label:30} | touches={TOUCHES:2} | Rss={:6}K Pss={:6}K AnonHuge={:6}K | dirty_pages={dirty}",
                smaps.rss_kib, smaps.pss_kib, smaps.anon_huge_kib,
            );
            host.release_region(region.id).expect("release_region");
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn bench_kvm_guest_ram() {
        use core::sync::atomic::Ordering;
        use rvisor_kernel_platform::kvm::x86_64::X86_64;
        use rvisor_kernel_platform::{
            GuestRam, Kvm, MachineArch, X86_64VcpuConfig, X86_64VmConfig,
        };

        println!("\n=== (d) KVM GuestRam x86-64 (64 MiB, 256 MiB; {ROUNDS} rounds) ===");
        let Ok(kvm) = Kvm::open() else {
            println!("KVM unavailable (/dev/kvm); skipping KVM GuestRam benchmark");
            return;
        };

        for mib in SIZES_MIB {
            let bytes = mib * 1024 * 1024;
            let pages = bytes / PAGE;
            let mask = pages - 1;

            for variant in [
                RegionVariant::Default4k,
                RegionVariant::DenseHugepage,
                RegionVariant::DenseCollapse,
            ] {
                let mut fill_ms = [0.0f64; ROUNDS];
                let mut collapse_ms = [0.0f64; ROUNDS];
                let mut rand_ns = [0.0f64; ROUNDS];
                let mut slot_us = [0.0f64; ROUNDS];
                let mut dirty_toggle_us = [0.0f64; ROUNDS];
                let mut last_smaps = SmapsStats::default();
                let mut collapse_note = "";

                for r in 0..ROUNDS {
                    let ram = match variant {
                        RegionVariant::Default4k => {
                            GuestRam::reserve(bytes as u64).expect("GuestRam::reserve")
                        }
                        RegionVariant::DenseHugepage | RegionVariant::DenseCollapse => {
                            GuestRam::reserve_dense(bytes as u64).expect("GuestRam::reserve_dense")
                        }
                    };

                    // Host-side dense fill across all 4 KiB pages.
                    let tf = Instant::now();
                    for p in 0..pages {
                        ram.store_u64(
                            (p * PAGE) as u64,
                            (p as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15),
                            Ordering::Relaxed,
                        )
                        .expect("store_u64");
                    }
                    fill_ms[r] = tf.elapsed().as_secs_f64() * 1e3;

                    if matches!(variant, RegionVariant::DenseCollapse) {
                        let tc = Instant::now();
                        match ram.collapse_hugepages(0, bytes) {
                            Ok(true) => collapse_ms[r] = tc.elapsed().as_secs_f64() * 1e3,
                            Ok(false) => collapse_note = " [collapse:unsupported]",
                            Err(_) => collapse_note = " [collapse:err]",
                        }
                    }

                    // Random 4 KiB-stride reads through GuestRam::load_u64.
                    let mut state = 0x9e37_79b9_7f4a_7c15u64;
                    let mut acc = 0u64;
                    let tr = Instant::now();
                    for _ in 0..RANDOM_ACCESSES {
                        state ^= state >> 12;
                        state ^= state << 25;
                        state ^= state >> 27;
                        let idx = (state.wrapping_mul(0x2545_f491_4f6c_dd1d) as usize) & mask;
                        let v = ram
                            .load_u64((idx * PAGE) as u64, Ordering::Relaxed)
                            .expect("load_u64");
                        acc = acc.wrapping_add(v);
                    }
                    black_box(acc);
                    rand_ns[r] = tr.elapsed().as_secs_f64() * 1e9 / RANDOM_ACCESSES as f64;

                    last_smaps = smaps_stats_for_range(ram.host_base(), bytes);

                    // Register memslot on a KVM VM and measure dirty-log toggle latency.
                    let machine =
                        X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
                            .expect("X86_64::build");
                    let ts = Instant::now();
                    machine
                        .vm
                        .set_ram(0, 0x1_0000_0000, &ram, false)
                        .expect("set_ram");
                    slot_us[r] = ts.elapsed().as_secs_f64() * 1e6;

                    let td = Instant::now();
                    machine
                        .start_dirty_tracking()
                        .expect("start_dirty_tracking");
                    machine.stop_dirty_tracking().expect("stop_dirty_tracking");
                    dirty_toggle_us[r] = td.elapsed().as_secs_f64() * 1e6;
                }

                let f = Stats3::new(fill_ms);
                let gib_s = (bytes as f64 / (1024.0 * 1024.0 * 1024.0)) / (f.median() / 1e3);
                let rn = Stats3::new(rand_ns);
                let su = Stats3::new(slot_us);
                let dt = Stats3::new(dirty_toggle_us);
                let extra = if matches!(variant, RegionVariant::DenseCollapse) {
                    let cm = Stats3::new(collapse_ms);
                    format!(" | collapse={:.2}ms{collapse_note}", cm.median())
                } else {
                    String::new()
                };
                println!(
                    "{mib:3} MiB | {:19} | fill={:6.2}ms [{:5.2}..{:5.2}] ({:5.2} GiB/s) | rand4k={:5.2}ns [{:4.2}..{:4.2}] | Rss={:6}K Pss={:6}K AnonHuge={:6}K | set_ram={:6.1}us | dirty_toggle={:6.1}us{extra}",
                    variant.label(),
                    f.median(),
                    f.min(),
                    f.max(),
                    gib_s,
                    rn.median(),
                    rn.min(),
                    rn.max(),
                    last_smaps.rss_kib,
                    last_smaps.pss_kib,
                    last_smaps.anon_huge_kib,
                    su.median(),
                    dt.median(),
                );
            }
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn bench_kvm_guest_ram() {
        println!("\n=== (d) KVM GuestRam x86-64: skipped on non-x86_64 ===");
    }

    pub fn run() {
        let host = LinuxHost::with_registry(Arc::new(BackingRegistry::new()));
        println!("=== hugepage_slabs evaluation benchmark ===");
        println!(
            "arch={} | host_page_size={} | thp.enabled={} | thp.defrag={} | thp.shmem_enabled={}",
            std::env::consts::ARCH,
            host.page_size(),
            read_sysfs("/sys/kernel/mm/transparent_hugepage/enabled"),
            read_sysfs("/sys/kernel/mm/transparent_hugepage/defrag"),
            read_sysfs("/sys/kernel/mm/transparent_hugepage/shmem_enabled"),
        );

        bench_private_anon(&host);
        bench_shared_memfd(&host);
        bench_sparse_sandbox(&host);
        bench_kvm_guest_ram();
    }
}
