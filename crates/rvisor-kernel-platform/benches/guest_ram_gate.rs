//! Per-call cost of `GuestRam` accessors on a reserved region that never had a `MissingWatch`
//! (`plain`), beside one whose active watch has supplied every page (`watched`), and the cost
//! of the error an accessor returns for a page whose resolver failed (`refused`).
//!
//! `plain` and `watched` run in one invocation on regions of the same size, in alternating
//! order across repetitions. The offsets walk a window of the region: a 32 KiB one, which
//! stays in the first-level cache and shows the check by itself, and the whole region, where
//! each call also misses the cache.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench guest_ram_gate`

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("guest_ram_gate benchmark requires Linux x86_64 or aarch64");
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
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::GuestRam;

    const WARMUP: usize = 2;
    const REPS: usize = 15;
    const REGION: u64 = 16 << 20;
    const UNIT: u64 = 64 << 10;
    const SPAN: u64 = 8 << 10;
    const STRIDE: u64 = 4160;
    const WINDOWS: [(&str, u64); 2] = [("32 KiB", 32 << 10), ("16 MiB", REGION)];

    struct Op {
        label: &'static str,
        iters: u64,
        call: fn(&GuestRam, u64, &mut [u8]),
    }

    const OPS: [Op; 5] = [
        Op {
            label: "load_u16",
            iters: 4_000_000,
            call: |ram, off, _| {
                black_box(ram.load_u16(off, Ordering::Relaxed).expect("load_u16"));
            },
        },
        Op {
            label: "store_u32",
            iters: 4_000_000,
            call: |ram, off, _| ram.store_u32(off, 7, Ordering::Relaxed).expect("store_u32"),
        },
        Op {
            label: "read 64 B",
            iters: 4_000_000,
            call: |ram, off, buf| ram.read(off, &mut buf[..64]).expect("read"),
        },
        Op {
            label: "write 64 B",
            iters: 4_000_000,
            call: |ram, off, buf| ram.write(off, &buf[..64]).expect("write"),
        },
        Op {
            label: "read 8 KiB",
            iters: 400_000,
            call: |ram, off, buf| ram.read(off, buf).expect("read"),
        },
    ];

    fn load_average() -> String {
        match fs::read_to_string("/proc/loadavg") {
            Ok(s) => s.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
            Err(_) => "unavailable".to_owned(),
        }
    }

    /// Returns `(median, min, max)`.
    fn summarize(samples: &mut [f64]) -> (f64, f64, f64) {
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let median = if n.is_multiple_of(2) {
            0.5 * (samples[n / 2 - 1] + samples[n / 2])
        } else {
            samples[n / 2]
        };
        (median, samples[0], samples[n - 1])
    }

    /// Nanoseconds a call, over offsets that walk the first `window` bytes of the region.
    fn time_rep(ram: &GuestRam, op: &Op, window: u64, buf: &mut [u8]) -> f64 {
        let start = Instant::now();
        let mut off = 0;
        for _ in 0..op.iters {
            (op.call)(black_box(ram), off, buf);
            off = (off + STRIDE) % (window - SPAN);
        }
        black_box(&*buf);
        start.elapsed().as_nanos() as f64 / op.iters as f64
    }

    pub fn run() {
        let plain = GuestRam::reserve(REGION).expect("reserve");
        let watched = Arc::new(GuestRam::reserve(REGION).expect("reserve"));
        let refused = GuestRam::reserve(UNIT).expect("reserve");

        let unit = vec![0u8; UNIT as usize];
        let watched_cb = Arc::clone(&watched);
        let unit_cb = unit.clone();
        let watch = match watched.watch_missing(&[(0, REGION)], move |off, _| {
            watched_cb.fill(off - off % UNIT, &unit_cb)
        }) {
            Ok(watch) => watch,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping guest_ram_gate benchmark: kernel-mode userfaultfd unavailable");
                return;
            }
            Err(err) => panic!("watch_missing: {err:?}"),
        };
        let refusing = refused
            .watch_missing(&[(0, UNIT)], |_, _| Err(PlatformError::Backend(5)))
            .expect("watch_missing");

        // Every page of both regions is in place before anything is timed.
        for off in (0..REGION).step_by(UNIT as usize) {
            plain.write(off, &unit).expect("write");
            watched.write(off, &unit).expect("write");
        }

        println!("=== GuestRam accessors: a region never watched, beside a watched one ===");
        println!("reps={REPS}, warmup={WARMUP}, region={REGION} bytes, stride={STRIDE}");
        println!("load average at start: {}", load_average());
        println!(
            "{:<10} | {:<6} | {:>8} | {:<7} | {:>9} | {:>9} | {:>9} | {:>9}",
            "op", "window", "iters", "region", "median ns", "min ns", "max ns", "vs plain"
        );

        let mut buf = vec![0u8; SPAN as usize];
        for (window_label, window) in WINDOWS {
            for op in &OPS {
                let (mut p, mut w) = (Vec::with_capacity(REPS), Vec::with_capacity(REPS));
                for rep in 0..WARMUP + REPS {
                    let (a, b) = if rep.is_multiple_of(2) {
                        let a = time_rep(&plain, op, window, &mut buf);
                        (a, time_rep(&watched, op, window, &mut buf))
                    } else {
                        let b = time_rep(&watched, op, window, &mut buf);
                        (time_rep(&plain, op, window, &mut buf), b)
                    };
                    if rep >= WARMUP {
                        p.push(a);
                        w.push(b);
                    }
                }
                let (p, w) = (summarize(&mut p), summarize(&mut w));
                for (region, s, delta) in [
                    ("plain", p, String::from("-")),
                    ("watched", w, format!("{:+.2} ns", w.0 - p.0)),
                ] {
                    println!(
                        "{:<10} | {:<6} | {:>8} | {:<7} | {:>9.2} | {:>9.2} | {:>9.2} | {:>9}",
                        op.label, window_label, op.iters, region, s.0, s.1, s.2, delta
                    );
                }
            }
        }

        const REFUSALS: u64 = 400_000;
        let mut samples = Vec::with_capacity(REPS);
        for rep in 0..WARMUP + REPS {
            let start = Instant::now();
            for _ in 0..REFUSALS {
                black_box(refused.read(8, &mut buf[..8])).expect_err("a refused page");
            }
            if rep >= WARMUP {
                samples.push(start.elapsed().as_nanos() as f64 / REFUSALS as f64);
            }
        }
        let s = summarize(&mut samples);
        println!(
            "{:<10} | {:<6} | {:>8} | {:<7} | {:>9.2} | {:>9.2} | {:>9.2} | {:>9}",
            "read 8 B", "-", REFUSALS, "refused", s.0, s.1, s.2, "-"
        );
        println!("load average at end: {}", load_average());

        assert_eq!(refusing.error(), Some(PlatformError::Backend(5)));
        watch.stop().expect("stop the watch");
    }
}
