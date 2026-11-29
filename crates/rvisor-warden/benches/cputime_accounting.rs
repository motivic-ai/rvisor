#![forbid(unsafe_code)]

//! What CPU-time accounting adds to one guest syscall round trip.
//!
//! The run loop wraps every `Platform::run` in `TaskTables::in_user_mode`, which
//! reads the host monotonic clock on the way in and on the way out. This
//! measures that wrapper around a no-op `run` against the bare no-op, the clock
//! read alone, and the stop/start pair a blocking wait pays, all with the Linux
//! `Host` the warden uses.
//!
//! Run optimised via:
//! `cargo bench -p rvisor-warden --bench cputime_accounting`

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use rvisor_kernel_core::host;
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::{TaskHandleSet, TaskTables};
use rvisor_warden::runtime::ensure_host_initialized;

const N: u64 = 20_000_000;
const TRIALS: usize = 7;

#[inline(never)]
fn fake_run(x: &mut u64) {
    *x = black_box(x.wrapping_add(1));
}

fn trial(mut f: impl FnMut()) -> f64 {
    let t0 = Instant::now();
    for _ in 0..N {
        f();
    }
    t0.elapsed().as_nanos() as f64 / N as f64
}

fn report(name: &str, mut f: impl FnMut()) -> f64 {
    let mut samples: Vec<f64> = (0..TRIALS).map(|_| trial(&mut f)).collect();
    samples.sort_by(|a, b| a.total_cmp(b));
    let (min, med, max) = (samples[0], samples[TRIALS / 2], samples[TRIALS - 1]);
    println!("{name:<44} | {med:>7.2} [{min:>7.2} .. {max:>7.2}]");
    med
}

fn main() {
    ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = TaskTables::new(Arc::clone(&quiescence)).expect("task tables");
    let thread = quiescence.register();
    let spawned = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .expect("init task");
    let task = spawned.task;
    tasks.cpu_clock_start(task);

    println!("rvisor-warden CPU-time accounting cost");
    println!(
        "Host OS/arch: {} / {}, {N} iterations x {TRIALS} trials, ns per iteration",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("{:<44} | {:>7} [{:>7} .. {:>7}]", "case", "median", "min", "max");

    let mut x = 0u64;
    let bare = report("bare run (no accounting)", || fake_run(&mut x));
    report("host().monotonic_nanos()", || {
        black_box(host().monotonic_nanos());
    });
    let user = report("in_user_mode(run)  [every syscall]", || {
        tasks.in_user_mode(task, || fake_run(&mut x))
    });
    report("cpu_clock_stop + start  [every blocking wait]", || {
        tasks.cpu_clock_stop(task);
        tasks.cpu_clock_start(task);
    });
    println!("accounting per syscall (median - bare median): {:.2} ns", user - bare);
    black_box(x);
}
