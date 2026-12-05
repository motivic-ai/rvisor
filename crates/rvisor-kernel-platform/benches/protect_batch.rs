//! Benchmark comparing per-range `Platform::protect` vs batched
//! `Platform::protect_batch` on `SeccompTrapPlatform` (`#1483`).
//!
//! Run on Linux arm64 or x86-64:
//! `cargo bench -p rvisor-kernel-platform --bench protect_batch`

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod imp {
    use std::sync::Arc;
    use std::time::Instant;

    use rvisor_kernel_core::{ExtentRun, GuestRange, Host, MapSource, Platform, Prot};
    use rvisor_kernel_platform::{
        BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform,
    };

    const PAGE_SIZE: u64 = 4096;
    const BASE_VA: u64 = 0x1000_0000;
    const MAX_PAGES: usize = 256;
    const COUNTS: &[usize] = &[1, 8, 32, 64, 128, 256];
    const WARMUP: usize = 20;
    const ITERS: usize = 200;

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    pub fn run() {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            registry,
            SeccompTrapConfig {
                stub_pool_size: 0,
                ..SeccompTrapConfig::default()
            },
        )
        .expect("SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");

        let backing = host
            .alloc_backing(MAX_PAGES * (PAGE_SIZE as usize))
            .expect("alloc_backing");
        plat.map(
            space,
            GuestRange::new(BASE_VA, (MAX_PAGES as u64) * PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: (MAX_PAGES as u64) * PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map");

        println!(
            "arch={} pages_max={} iters={} (alternating RO/RW on distinct 4 KiB pages)",
            std::env::consts::ARCH,
            MAX_PAGES,
            ITERS
        );
        println!(
            "{:<8} {:>14} {:>14} {:>14} {:>14} {:>10}",
            "ranges", "loop_p50_us", "loop_p95_us", "batch_p50_us", "batch_p95_us", "speedup"
        );

        for &n in COUNTS {
            let ro_ops: Vec<(GuestRange, Prot)> = (0..n)
                .map(|i| {
                    (
                        GuestRange::new(BASE_VA + (i as u64) * PAGE_SIZE, PAGE_SIZE),
                        Prot::READ,
                    )
                })
                .collect();
            let rw_ops: Vec<(GuestRange, Prot)> = (0..n)
                .map(|i| {
                    (
                        GuestRange::new(BASE_VA + (i as u64) * PAGE_SIZE, PAGE_SIZE),
                        Prot::READ.union(Prot::WRITE),
                    )
                })
                .collect();

            // Warmup both modes.
            for w in 0..WARMUP {
                let ops = if w % 2 == 0 { &ro_ops } else { &rw_ops };
                for &(r, p) in ops {
                    plat.protect(space, r, p).expect("warmup protect");
                }
                plat.protect_batch(space, ops)
                    .expect("warmup protect_batch");
            }

            let mut loop_us = Vec::with_capacity(ITERS);
            for i in 0..ITERS {
                let ops = if i % 2 == 0 { &ro_ops } else { &rw_ops };
                let t0 = Instant::now();
                for &(r, p) in ops {
                    plat.protect(space, r, p).expect("loop protect");
                }
                loop_us.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            loop_us.sort_by(f64::total_cmp);

            let mut batch_us = Vec::with_capacity(ITERS);
            for i in 0..ITERS {
                let ops = if i % 2 == 0 { &ro_ops } else { &rw_ops };
                let t0 = Instant::now();
                plat.protect_batch(space, ops).expect("protect_batch");
                batch_us.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            batch_us.sort_by(f64::total_cmp);

            let lp50 = percentile(&loop_us, 0.50);
            let lp95 = percentile(&loop_us, 0.95);
            let bp50 = percentile(&batch_us, 0.50);
            let bp95 = percentile(&batch_us, 0.95);
            println!(
                "{:<8} {:>14.2} {:>14.2} {:>14.2} {:>14.2} {:>9.2}x",
                n,
                lp50,
                lp95,
                bp50,
                bp95,
                lp50 / bp50
            );
        }

        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(backing.id).expect("release_region");
    }
}

fn main() {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    imp::run();

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    println!("protect_batch bench requires Linux aarch64 or x86_64; skipping.");
}
