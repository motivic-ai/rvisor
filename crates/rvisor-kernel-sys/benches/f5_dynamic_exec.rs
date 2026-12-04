#![forbid(unsafe_code)]
//! Package F5 benchmarks on `SeccompTrapPlatform`, one run, dynamically linked musl guests:
//!
//! 1. `clock_gettime(CLOCK_MONOTONIC)` cost: native on the host, rvisor without a vDSO
//!    (every call traps), rvisor with the platform vDSO mapped via `AT_SYSINFO_EHDR`.
//! 2. Loading a dynamic hello-world (exe + `ld-musl`) by copying segment bytes
//!    (`ElfImage::Bytes`) versus mapping them from a `FileContent` (`ElfImage::Content`):
//!    time inside `load_elf64` and time for the guest to run to exit (page faults included).
//!
//! `cargo bench -p rvisor-kernel-sys --bench f5_dynamic_exec`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../tests/live_x86_64/mod.rs"]
mod live_x86_64;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    use std::time::Duration;

    use live_x86_64::{
        CLOCK_C, HELLO_C, Opts, compile_c, host_state, ns_per_call, run_guest, run_native, temp_dir,
    };
    use rvisor_kernel_sys::TaskExit;

    const RUNS: usize = 5;
    const LOAD_RUNS: usize = 21;
    const FAST_CALLS: &str = "1000000";
    const TRAP_CALLS: &str = "50000";

    fn stats(mut s: Vec<f64>) -> (f64, f64, f64) {
        s.sort_by(f64::total_cmp);
        (s[s.len() / 2], s[0], s[s.len() - 1])
    }
    fn us(d: Duration) -> f64 {
        d.as_secs_f64() * 1e6
    }

    let Some(platform) = host_state().platform.clone() else {
        println!("skipped: SeccompTrapPlatform unsupported on this host");
        return;
    };
    let dir = temp_dir("rvisor-bench-f5");
    let (Some(clock), Some(hello)) = (
        compile_c(&dir, "musl-gcc", "clock", CLOCK_C),
        compile_c(&dir, "musl-gcc", "hello", HELLO_C),
    ) else {
        println!("skipped: musl-gcc unavailable");
        return;
    };
    println!(
        "invariant TSC: {}",
        rvisor_kernel_platform::vdso::x86_64::has_invariant_tsc()
    );

    // 1. clock_gettime with and without the vDSO.
    let mut rows: Vec<(&str, Vec<f64>, u64)> = Vec::new();
    let mut native = Vec::new();
    for _ in 0..RUNS {
        let out = run_native(&dir.path().join("clock"), &[FAST_CALLS]).expect("native run");
        native.push(ns_per_call(&out).expect("native ns_per_call"));
    }
    rows.push(("native", native, 0));
    for (label, vdso, calls) in [
        ("rvisor systrap, no vDSO", false, TRAP_CALLS),
        ("rvisor systrap, vDSO", true, FAST_CALLS),
    ] {
        let argv: &[&[u8]] = &[b"/bin/clock", calls.as_bytes()];
        let opts = Opts {
            vdso,
            ..Opts::default()
        };
        let mut samples = Vec::new();
        let mut traps = 0;
        for _ in 0..RUNS {
            let run = run_guest(&platform, &clock, argv, opts, &[]);
            assert_eq!(run.exit, TaskExit::GroupExited(0));
            samples.push(ns_per_call(&run.stdout).expect("guest ns_per_call"));
            traps = run.hooks.clock_gettime;
        }
        rows.push((label, samples, traps));
    }
    println!("\nclock_gettime(CLOCK_MONOTONIC), ns per call, {RUNS} runs");
    println!(
        "{:<26} {:>10} {:>10} {:>10} {:>16}",
        "column", "median", "min", "max", "clock traps/run"
    );
    for (label, s, traps) in rows {
        let (med, min, max) = stats(s);
        println!("{label:<26} {med:>10.1} {min:>10.1} {max:>10.1} {traps:>16}");
    }

    // 2. Copy vs map for the exe + interpreter.
    println!("\ndynamic musl hello (exe + ld-musl), microseconds, {LOAD_RUNS} runs");
    println!(
        "{:<26} {:>12} {:>12} {:>12} {:>12}",
        "loader input", "load median", "load min", "run median", "run min"
    );
    for (label, content) in [("Bytes (copy)", false), ("Content (map)", true)] {
        let opts = Opts {
            content,
            ..Opts::default()
        };
        let (mut load, mut run_t) = (Vec::new(), Vec::new());
        for _ in 0..LOAD_RUNS {
            let run = run_guest(&platform, &hello, &[b"/bin/hello"], opts, &[]);
            assert_eq!(run.exit, TaskExit::GroupExited(0));
            load.push(us(run.load));
            run_t.push(us(run.wall));
        }
        let (lm, lmin, _) = stats(load);
        let (rm, rmin, _) = stats(run_t);
        println!("{label:<26} {lm:>12.1} {lmin:>12.1} {rm:>12.1} {rmin:>12.1}");
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("skipped: f5_dynamic_exec needs Linux x86-64");
}
