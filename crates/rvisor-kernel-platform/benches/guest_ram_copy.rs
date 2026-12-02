//! Throughput comparison of byte-wise (`AtomicU8`) vs word-wise (`AtomicU64`
//! with `AtomicU8` head/tail) `GuestRam::read` and `GuestRam::write`.
//!
//! Compares `GuestRam::read_bytewise` / `GuestRam::write_bytewise` against
//! `GuestRam::read` / `GuestRam::write` on the same mapping in one invocation,
//! alternating order across repetitions.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench guest_ram_copy`

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("guest_ram_copy benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use std::fs;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    const WARMUP: usize = 2;
    const REPS: usize = 15;
    const BYTES_PER_REP: usize = 32 << 20;
    const OFFSETS: [u64; 2] = [0, 3];

    struct Case {
        label: &'static str,
        size: usize,
        iters: usize,
    }

    const CASES: [Case; 6] = [
        Case {
            label: "64 B",
            size: 64,
            iters: BYTES_PER_REP / 64,
        },
        Case {
            label: "512 B",
            size: 512,
            iters: BYTES_PER_REP / 512,
        },
        Case {
            label: "4 KiB",
            size: 4 << 10,
            iters: BYTES_PER_REP / (4 << 10),
        },
        Case {
            label: "64 KiB",
            size: 64 << 10,
            iters: BYTES_PER_REP / (64 << 10),
        },
        Case {
            label: "1 MiB",
            size: 1 << 20,
            iters: BYTES_PER_REP / (1 << 20),
        },
        Case {
            label: "16 MiB",
            size: 16 << 20,
            iters: BYTES_PER_REP / (16 << 20),
        },
    ];

    fn load_average() -> String {
        match fs::read_to_string("/proc/loadavg") {
            Ok(s) => s.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
            Err(_) => "unavailable".to_owned(),
        }
    }

    /// Returns `(median, min, max)` in bytes per second.
    fn summarize_bps(samples: &mut [f64]) -> (f64, f64, f64) {
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let median = if !n.is_multiple_of(2) {
            samples[n / 2]
        } else {
            0.5 * (samples[n / 2 - 1] + samples[n / 2])
        };
        (median, samples[0], samples[n - 1])
    }

    fn time_rep(total_bytes: f64, f: impl FnOnce()) -> f64 {
        let start = Instant::now();
        f();
        let secs = start.elapsed().as_secs_f64();
        total_bytes / secs
    }

    fn measure_pair<T: ?Sized>(
        total_bytes: f64,
        buf: &mut T,
        mut bytewise: impl FnMut(&mut T),
        mut word: impl FnMut(&mut T),
    ) -> ((f64, f64, f64), (f64, f64, f64)) {
        let mut bw_bps = Vec::with_capacity(REPS);
        let mut wd_bps = Vec::with_capacity(REPS);

        for rep in 0..WARMUP + REPS {
            let (bw, wd) = if rep.is_multiple_of(2) {
                let bw = time_rep(total_bytes, || bytewise(buf));
                let wd = time_rep(total_bytes, || word(buf));
                (bw, wd)
            } else {
                let wd = time_rep(total_bytes, || word(buf));
                let bw = time_rep(total_bytes, || bytewise(buf));
                (bw, wd)
            };
            if rep >= WARMUP {
                bw_bps.push(bw);
                wd_bps.push(wd);
            }
        }

        (summarize_bps(&mut bw_bps), summarize_bps(&mut wd_bps))
    }

    fn print_pair(op: &str, offset: u64, case: &Case, bw: (f64, f64, f64), wd: (f64, f64, f64)) {
        let ratio = wd.0 / bw.0;
        println!(
            "{op:<5} | {:>3} | {:<6} | {:>6} | {:<8} | {:>14.0} | {:>14.0} | {:>14.0} | {:>9.3} | {:>7}",
            offset,
            case.label,
            case.iters,
            "bytewise",
            bw.0,
            bw.1,
            bw.2,
            bw.0 / 1e9,
            "-"
        );
        println!(
            "{op:<5} | {:>3} | {:<6} | {:>6} | {:<8} | {:>14.0} | {:>14.0} | {:>14.0} | {:>9.3} | {:>6.2}x",
            offset,
            case.label,
            case.iters,
            "word",
            wd.0,
            wd.1,
            wd.2,
            wd.0 / 1e9,
            ratio
        );
    }

    pub fn run() {
        let max_size = CASES.last().expect("cases").size;
        // 64 KiB pad handles 4 KiB, 16 KiB and 64 KiB host pages while covering max offset.
        let mapping_bytes = max_size + (64 << 10);

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(mapping_bytes).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        let src: Vec<u8> = (0..max_size)
            .map(|i| (i.wrapping_mul(31).wrapping_add(17)) as u8)
            .collect();
        let mut dst = vec![0u8; max_size];

        // Fault in guest and monitor pages before timing.
        ram.write(0, &src).expect("prefault guest");
        ram.write(64 << 10, &src).expect("prefault guest tail");
        ram.read(0, &mut dst).expect("prefault dst");

        println!("=== GuestRam::read / GuestRam::write: bytewise vs word copy ===");
        println!("reps={REPS}, warmup={WARMUP}, bytes_per_rep={BYTES_PER_REP}");
        let sizes_desc: Vec<String> = CASES
            .iter()
            .map(|c| format!("{} (iters={})", c.label, c.iters))
            .collect();
        println!("sizes: {}", sizes_desc.join(", "));
        println!("offsets: 0, 3");
        println!("load average at start: {}", load_average());
        println!(
            "{:<5} | {:>3} | {:<6} | {:>6} | {:<8} | {:>14} | {:>14} | {:>14} | {:>9} | {:>7}",
            "op",
            "off",
            "size",
            "iters",
            "variant",
            "median B/s",
            "min B/s",
            "max B/s",
            "med GB/s",
            "vs byte"
        );

        for &offset in &OFFSETS {
            for case in &CASES {
                let total_bytes = (case.size * case.iters) as f64;
                let dst_slice = &mut dst[..case.size];

                let (bw, wd) = measure_pair(
                    total_bytes,
                    dst_slice,
                    |buf| {
                        for _ in 0..case.iters {
                            ram.read_bytewise(offset, black_box(buf))
                                .expect("read_bytewise");
                            black_box(&*buf);
                        }
                    },
                    |buf| {
                        for _ in 0..case.iters {
                            ram.read(offset, black_box(buf)).expect("read");
                            black_box(&*buf);
                        }
                    },
                );
                print_pair("read", offset, case, bw, wd);
            }
        }

        for &offset in &OFFSETS {
            for case in &CASES {
                let total_bytes = (case.size * case.iters) as f64;
                let mut src_slice = &src[..case.size];

                let (bw, wd) = measure_pair(
                    total_bytes,
                    &mut src_slice,
                    |buf| {
                        for _ in 0..case.iters {
                            ram.write_bytewise(offset, black_box(*buf))
                                .expect("write_bytewise");
                        }
                    },
                    |buf| {
                        for _ in 0..case.iters {
                            ram.write(offset, black_box(*buf)).expect("write");
                        }
                    },
                );
                print_pair("write", offset, case, bw, wd);
            }
        }

        println!("load average at end: {}", load_average());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }
}
