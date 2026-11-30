//! Host clock reads (issue #479): the raw `clock_gettime` syscall, which `LinuxHost` issued
//! before, against `LinuxHost`'s clock reads, which now go through libc to the host vDSO, for
//! `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME` and `CLOCK_REALTIME`. `std::time::Instant::now()` and
//! `SystemTime::now()` (libc `clock_gettime` as well) are references. Every round runs every
//! row, starting one row later each round, so the rows interleave in one process. Every row is
//! called through the same `dyn Fn`, so each carries the same indirect-call overhead.
//!
//! `cargo bench -p rvisor-kernel-platform --bench host_clock`

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("host_clock benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    use std::hint::black_box;
    use std::time::{Instant, SystemTime};

    use rvisor_kernel_abi::time::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME, Timespec};
    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::LinuxHost;

    const ROUNDS: usize = 21;
    const ITERS: u32 = 200_000;

    /// The raw syscall, the same instruction sequence as `sys::clock_gettime_syscall`.
    #[inline(always)]
    fn raw(clock_id: i32) -> u64 {
        let mut ts = Timespec::default();
        let ret: isize;
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `clock_gettime(2)` writes one `struct timespec` to the valid `&mut ts`.
        unsafe {
            std::arch::asm!(
                "syscall",
                inlateout("rax") 228isize => ret,
                in("rdi") clock_id as isize,
                in("rsi") &mut ts as *mut Timespec,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: `clock_gettime(2)` writes one `struct timespec` to the valid `&mut ts`.
        unsafe {
            std::arch::asm!(
                "svc #0",
                in("x8") 113usize,
                inlateout("x0") clock_id as isize => ret,
                in("x1") &mut ts as *mut Timespec,
                options(nostack),
            );
        }
        assert_eq!(ret, 0, "clock_gettime({clock_id})");
        (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
    }

    let host = LinuxHost::new();
    type Row<'a> = (&'static str, Box<dyn Fn() -> u64 + 'a>);
    let rows: Vec<Row<'_>> = vec![
        (
            "raw syscall   CLOCK_MONOTONIC",
            Box::new(|| raw(CLOCK_MONOTONIC)),
        ),
        (
            "raw syscall   CLOCK_BOOTTIME",
            Box::new(|| raw(CLOCK_BOOTTIME)),
        ),
        (
            "raw syscall   CLOCK_REALTIME",
            Box::new(|| raw(CLOCK_REALTIME)),
        ),
        (
            "LinuxHost     monotonic_nanos",
            Box::new(|| host.monotonic_nanos()),
        ),
        (
            "LinuxHost     boottime_nanos",
            Box::new(|| host.boottime_nanos()),
        ),
        (
            "LinuxHost     realtime_nanos",
            Box::new(|| host.realtime_nanos()),
        ),
        (
            "std           Instant::now",
            Box::new(|| {
                black_box(Instant::now());
                0
            }),
        ),
        (
            "std           SystemTime::now",
            Box::new(|| {
                black_box(SystemTime::now());
                0
            }),
        ),
    ];

    let read = |path: &str| {
        std::fs::read_to_string(path).map_or_else(|_| "?".into(), |s| s.trim().to_owned())
    };
    println!(
        "host_clock: kernel {}, clocksource {}, target_env {:?}, {ROUNDS} rounds x {ITERS} reads per row",
        read("/proc/sys/kernel/osrelease"),
        read("/sys/devices/system/clocksource/clocksource0/current_clocksource"),
        if cfg!(target_env = "musl") {
            "musl"
        } else {
            "gnu"
        },
    );

    // Warm up every row (libc resolves the vDSO symbols on first use).
    for (_, f) in &rows {
        for _ in 0..10_000 {
            black_box(f());
        }
    }

    let mut ns: Vec<Vec<f64>> = vec![Vec::with_capacity(ROUNDS); rows.len()];
    for round in 0..ROUNDS {
        for k in 0..rows.len() {
            let i = (round + k) % rows.len();
            let f = &rows[i].1;
            let t0 = Instant::now();
            for _ in 0..ITERS {
                black_box(f());
            }
            ns[i].push(t0.elapsed().as_nanos() as f64 / f64::from(ITERS));
        }
    }

    println!(
        "{:<32} {:>10} {:>10} {:>10}",
        "row (ns per call)", "median", "min", "max"
    );
    let mut medians = Vec::with_capacity(rows.len());
    for ((name, _), v) in rows.iter().zip(&mut ns) {
        v.sort_by(f64::total_cmp);
        let median = v[v.len() / 2];
        medians.push(median);
        println!(
            "{name:<32} {median:>10.2} {:>10.2} {:>10.2}",
            v[0],
            v[v.len() - 1]
        );
    }
    for (c, clock) in ["CLOCK_MONOTONIC", "CLOCK_BOOTTIME", "CLOCK_REALTIME"]
        .iter()
        .enumerate()
    {
        println!(
            "speedup {clock:<16} raw / LinuxHost = {:.1}x",
            medians[c] / medians[c + 3]
        );
    }
}
