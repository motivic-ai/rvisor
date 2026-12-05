//! Same-run benchmark comparing sequential `Platform::protect()` vs batched
//! `SeccompTrapPlatform::protect_batch()` across batch sizes `{4, 16, 64, 128}`
//! on Linux x86-64.
//!
//! Run: `cargo bench -p rvisor-kernel-platform --bench systrap_batch_protect`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("systrap_batch_protect benchmark requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::sync::Arc;
    use std::time::Instant;

    use rvisor_kernel_core::{ExtentRun, GuestRange, Host, MapSource, Platform, Prot};
    use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapPlatform};

    const PAGE: u64 = 4096;
    const BASE_VA: u64 = 0x1000_0000;
    const BATCH_SIZES: &[usize] = &[4, 16, 64, 128];
    const WARMUP_ITERS: usize = 50;
    const MEASURED_ITERS: usize = 500;

    fn median_ns(samples: &mut [u64]) -> u64 {
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    pub fn run() {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(registry).expect("SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");

        let max_n = *BATCH_SIZES.last().unwrap();
        // Alternate two distinct backings so adjacent pages stay separate VMAs.
        let r0 = host.alloc_backing(max_n * PAGE as usize).expect("alloc r0");
        let r1 = host.alloc_backing(max_n * PAGE as usize).expect("alloc r1");
        for i in 0..max_n {
            let region = if i % 2 == 0 { r0.id } else { r1.id };
            plat.map(
                space,
                GuestRange::new(BASE_VA + (i as u64) * PAGE, PAGE),
                MapSource::Extents(ExtentRun {
                    region,
                    offset: (i as u64) * PAGE,
                    len: PAGE,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map page");
        }

        println!("batch_size | seq_med_ns | batch_med_ns | speedup");
        println!("-----------+------------+--------------+--------");

        for &n in BATCH_SIZES {
            let ops_ro: Vec<(GuestRange, Prot)> = (0..n)
                .map(|i| {
                    (
                        GuestRange::new(BASE_VA + (i as u64) * PAGE, PAGE),
                        Prot::READ,
                    )
                })
                .collect();
            let ops_rw: Vec<(GuestRange, Prot)> = (0..n)
                .map(|i| {
                    (
                        GuestRange::new(BASE_VA + (i as u64) * PAGE, PAGE),
                        Prot::READ.union(Prot::WRITE),
                    )
                })
                .collect();

            for _ in 0..WARMUP_ITERS {
                for &(range, prot) in &ops_ro {
                    plat.protect(space, range, prot).expect("warmup seq ro");
                }
                for &(range, prot) in &ops_rw {
                    plat.protect(space, range, prot).expect("warmup seq rw");
                }
                plat.protect_batch(space, &ops_ro).expect("warmup batch ro");
                plat.protect_batch(space, &ops_rw).expect("warmup batch rw");
            }

            let mut seq_samples = Vec::with_capacity(MEASURED_ITERS);
            let mut batch_samples = Vec::with_capacity(MEASURED_ITERS);
            for _ in 0..MEASURED_ITERS {
                let t0 = Instant::now();
                for &(range, prot) in &ops_ro {
                    plat.protect(space, range, prot).expect("seq ro");
                }
                seq_samples.push(t0.elapsed().as_nanos() as u64);
                plat.protect_batch(space, &ops_rw).expect("reset rw");

                let t1 = Instant::now();
                plat.protect_batch(space, &ops_ro).expect("batch ro");
                batch_samples.push(t1.elapsed().as_nanos() as u64);
                plat.protect_batch(space, &ops_rw).expect("reset rw");
            }

            let seq_med = median_ns(&mut seq_samples);
            let batch_med = median_ns(&mut batch_samples);
            let speedup = seq_med as f64 / batch_med.max(1) as f64;
            println!("{n:>10} | {seq_med:>10} | {batch_med:>12} | {speedup:>6.2}x");
        }

        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(r0.id).expect("free r0");
        host.release_region(r1.id).expect("free r1");
    }
}
