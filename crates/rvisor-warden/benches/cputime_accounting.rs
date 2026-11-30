#![forbid(unsafe_code)]

//! What CPU-time accounting adds to one guest syscall round trip.
//!
//! The run loop wraps every `Platform::run` in `TaskTables::in_user_mode`, which
//! reads the host monotonic clock on the way in and on the way out. Part 1 times
//! that wrapper around a no-op `run` against the bare no-op, reading user time
//! from the host clock and from the ticker's coarse clock. Part 2 runs a guest
//! making `getppid` calls through the warden (coarse clock, as shipped) with the
//! accounting switched on and off in alternating rounds of the same process
//! (`set_user_time_accounting`).
//!
//! Run optimised via:
//! `cargo bench -p rvisor-warden --bench cputime_accounting`
//! (needs the `x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl` target).

use std::hint::black_box;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_core::host;
use rvisor_kernel_sys::TaskExit;
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::{TaskHandleSet, TaskTables, set_user_time_accounting};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{
    PlatformBackend, RunningSandbox, ensure_host_initialized, set_console_sink,
};

const MICRO_ITERS: u64 = 20_000_000;
const MICRO_TRIALS: usize = 7;
const GUEST_SYSCALLS: u64 = 100_000;
const GUEST_ROUNDS: usize = 7;

#[inline(never)]
fn fake_run(x: &mut u64) {
    *x = black_box(x.wrapping_add(1));
}

fn trial(mut f: impl FnMut()) -> f64 {
    let t0 = Instant::now();
    for _ in 0..MICRO_ITERS {
        f();
    }
    t0.elapsed().as_nanos() as f64 / MICRO_ITERS as f64
}

/// `(median, min, max)`.
fn stats(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    (
        samples[samples.len() / 2],
        samples[0],
        samples[samples.len() - 1],
    )
}

fn row(name: &str, samples: Vec<f64>) -> f64 {
    let (med, min, max) = stats(samples);
    println!("{name:<44} | {med:>8.2} [{min:>8.2} .. {max:>8.2}]");
    med
}

fn micro() {
    let quiescence = QuiescenceDomain::new();
    let tasks = TaskTables::new(Arc::clone(&quiescence)).expect("task tables");
    let thread = quiescence.register();
    let task = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .expect("init task")
        .task;
    tasks.cpu_clock_start(task);

    println!(
        "Part 1: run-loop wrapper, {MICRO_ITERS} iterations x {MICRO_TRIALS} trials, ns per iteration"
    );
    println!(
        "{:<44} | {:>8} [{:>8} .. {:>8}]",
        "case", "median", "min", "max"
    );
    let mut x = 0u64;
    let (mut bare, mut host_clock, mut coarse, mut off, mut clock) =
        (vec![], vec![], vec![], vec![], vec![]);
    for _ in 0..MICRO_TRIALS {
        bare.push(trial(|| fake_run(&mut x)));
        set_user_time_accounting(true);
        tasks.disable_coarse_cpu_clock();
        host_clock.push(trial(|| tasks.in_user_mode(task, || fake_run(&mut x))));
        tasks.enable_coarse_cpu_clock();
        coarse.push(trial(|| tasks.in_user_mode(task, || fake_run(&mut x))));
        set_user_time_accounting(false);
        off.push(trial(|| tasks.in_user_mode(task, || fake_run(&mut x))));
        clock.push(trial(|| {
            black_box(host().monotonic_nanos());
        }));
    }
    set_user_time_accounting(true);
    let bare = row("bare run", bare);
    let host_clock = row("in_user_mode(run), on, host clock", host_clock);
    let coarse = row("in_user_mode(run), on, coarse clock", coarse);
    let off = row("in_user_mode(run), accounting off", off);
    row("host().monotonic_nanos()", clock);
    println!(
        "on - off: host clock {:.2} ns, coarse clock {:.2} ns; off - bare: {:.2} ns",
        host_clock - off,
        coarse - off,
        off - bare
    );
    black_box(x);
}

/// `fixtures/syscall_loop.rs` for the host arch, compiled into a fresh temp dir.
fn syscall_loop_fixture() -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = if cfg!(target_arch = "x86_64") {
        "x86_64-unknown-linux-musl"
    } else {
        "aarch64-unknown-linux-musl"
    };
    let dir = std::env::temp_dir().join(format!("rvisor-cputime-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let out = dir.join("syscall-loop");
    let status = std::process::Command::new("rustc")
        .current_dir(&root)
        .args([
            "--edition=2024",
            "--target",
            target,
            "-C",
            "linker=rust-lld",
        ])
        .args([
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
        ])
        .args(["-O", "-o"])
        .arg(&out)
        .arg(root.join("fixtures/syscall_loop.rs"))
        .status()
        .expect("rustc for fixtures/syscall_loop.rs");
    let elf = std::fs::read(&out);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "building syscall-loop failed: {status}");
    elf.expect("read syscall-loop")
}

/// ns per guest syscall of one run, from the guest's own clock.
fn guest_run(backend: PlatformBackend, elf: &[u8], console: &Arc<Mutex<Vec<u8>>>) -> f64 {
    console.lock().unwrap().clear();
    let boot = ResolvedColdBoot {
        elf_bytes: elf.to_vec(),
        argv: vec![
            b"/bin/syscall-loop".to_vec(),
            GUEST_SYSCALLS.to_string().into_bytes(),
        ],
        envp: Vec::new(),
        execfn: b"/bin/syscall-loop".to_vec(),
        rootfs: None,
        tty: false,
    };
    let mut sb = RunningSandbox::launch_on_backend(backend, boot).expect("launch guest");
    let done = sb
        .recv_completion_timeout(Duration::from_secs(120))
        .expect("guest finished");
    assert_eq!(done.result, Ok(TaskExit::GroupExited(0)));
    let text = String::from_utf8_lossy(&console.lock().unwrap()).into_owned();
    let ns: f64 = text
        .lines()
        .find_map(|l| l.strip_prefix("ns "))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("no timing in guest output {text:?}"));
    ns / GUEST_SYSCALLS as f64
}

fn guest(backend: PlatformBackend, elf: &[u8], console: &Arc<Mutex<Vec<u8>>>) {
    println!();
    println!(
        "Part 2: guest getppid through the warden ({backend:?}), {GUEST_SYSCALLS} calls x {GUEST_ROUNDS} rounds per setting, ns per syscall"
    );
    println!(
        "{:<44} | {:>8} [{:>8} .. {:>8}]",
        "case", "median", "min", "max"
    );
    let (mut on, mut off) = (vec![], vec![]);
    guest_run(backend, elf, console);
    for round in 0..GUEST_ROUNDS {
        for enabled in [round % 2 == 0, round % 2 != 0] {
            set_user_time_accounting(enabled);
            let v = guest_run(backend, elf, console);
            if enabled { on.push(v) } else { off.push(v) }
        }
    }
    set_user_time_accounting(true);
    let (on_med, on_min, on_max) = stats(on.clone());
    let (off_med, off_min, off_max) = stats(off.clone());
    row("accounting on", on);
    row("accounting off", off);
    println!(
        "on - off medians: {:.2} ns; spread (max - min): on {:.2} ns, off {:.2} ns",
        on_med - off_med,
        on_max - on_min,
        off_max - off_min
    );
}

fn main() {
    ensure_host_initialized();
    println!("rvisor-warden CPU-time accounting cost");
    println!(
        "Host OS/arch: {} / {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!();
    micro();

    let elf = syscall_loop_fixture();
    let console = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&console);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.lock().unwrap().extend_from_slice(b)
    })));
    let mut backends = vec![PlatformBackend::SeccompTrap];
    if cfg!(target_arch = "x86_64") && std::path::Path::new("/dev/kvm").exists() {
        backends.push(PlatformBackend::Kvm);
    }
    for backend in backends {
        guest(backend, &elf, &console);
    }
    set_console_sink(None);
}
