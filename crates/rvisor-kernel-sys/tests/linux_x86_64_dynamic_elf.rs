#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Package F5 live: dynamically linked C programs built on the host run to completion on
//! `SeccompTrapPlatform` through `load_elf64`, fed the host's own interpreter bytes; and
//! the platform vDSO takes `clock_gettime` off the trap path. Skips cleanly when the host
//! lacks `SeccompTrapPlatform` or the compiler.

mod live_x86_64;

use live_x86_64::{CLOCK_C, HELLO_C, Opts, TempDir, compile_c, host_state, ns_per_call, run_guest};
use rvisor_kernel_arch::x86_64::syscall as x86_sys;
use rvisor_kernel_sys::TaskExit;

const HELLO_OUT: &[u8] = b"hello, dynamic world\n";

fn platform() -> Option<std::sync::Arc<rvisor_kernel_platform::SeccompTrapPlatform>> {
    let p = host_state().platform.clone();
    if p.is_none() {
        eprintln!("skipping: SeccompTrapPlatform unsupported on this host");
    }
    p
}

#[test]
fn live_musl_dynamic_hello_runs_through_ld_musl() {
    let Some(platform) = platform() else { return };
    let dir = TempDir::new("rvisor-f5-musl");
    let Some(exe) = compile_c(&dir, "musl-gcc", "hello", HELLO_C) else {
        eprintln!("skipping: musl-gcc unavailable");
        return;
    };
    for content in [false, true] {
        let opts = Opts {
            content,
            ..Opts::default()
        };
        let run = run_guest(&platform, &exe, &[b"/bin/hello"], opts, &[]);
        assert_eq!(
            run.exit,
            TaskExit::GroupExited(0),
            "{opts:?} syscalls seen: {:?}",
            run.hooks.seen
        );
        assert_eq!(run.stdout, HELLO_OUT, "{opts:?}");
        assert_eq!(run.interp_opened.len(), 1);
        assert!(
            run.interp_opened[0].starts_with(b"/lib/ld-musl-"),
            "interp {:?}",
            String::from_utf8_lossy(&run.interp_opened[0])
        );
    }
}

/// glibc's `ld.so` opens, stats, preads and maps `libc.so.6` itself.
#[test]
#[ignore = "acceptance: needs fstat/newfstatat, pread64, access and fd-backed mmap (kernel-sys-files)"]
fn live_glibc_dynamic_hello_runs_through_ld_linux() {
    let Some(platform) = platform() else { return };
    let dir = TempDir::new("rvisor-f5-glibc");
    let Some(exe) = compile_c(&dir, "gcc", "hello", HELLO_C) else {
        eprintln!("skipping: gcc unavailable");
        return;
    };
    let libc_path = "/lib/x86_64-linux-gnu/libc.so.6";
    let Ok(libc) = std::fs::read(libc_path) else {
        eprintln!("skipping: {libc_path} not present");
        return;
    };
    let opts = Opts {
        vdso: true,
        ..Opts::default()
    };
    let run = run_guest(
        &platform,
        &exe,
        &[b"/bin/hello"],
        opts,
        &[(libc_path, libc)],
    );
    assert_eq!(
        run.exit,
        TaskExit::GroupExited(0),
        "syscalls seen: {:?}",
        run.hooks.seen
    );
    assert_eq!(run.stdout, HELLO_OUT);
    assert_eq!(
        run.interp_opened,
        vec![b"/lib64/ld-linux-x86-64.so.2".to_vec()]
    );
}

#[test]
fn live_vdso_removes_clock_gettime_traps() {
    let Some(platform) = platform() else { return };
    let dir = TempDir::new("rvisor-f5-vdso");
    let Some(exe) = compile_c(&dir, "musl-gcc", "clock", CLOCK_C) else {
        eprintln!("skipping: musl-gcc unavailable");
        return;
    };
    const N: u64 = 20_000;
    let argv: &[&[u8]] = &[b"/bin/clock", b"20000"];

    let trap = run_guest(&platform, &exe, argv, Opts::default(), &[]);
    assert_eq!(trap.exit, TaskExit::GroupExited(0));
    assert!(
        trap.hooks.clock_gettime >= N,
        "{:?}",
        trap.hooks.clock_gettime
    );

    let vdso = Opts {
        vdso: true,
        ..Opts::default()
    };
    let fast = run_guest(&platform, &exe, argv, vdso, &[]);
    assert_eq!(fast.exit, TaskExit::GroupExited(0));
    let calibrated = rvisor_kernel_platform::vdso::x86_64::has_invariant_tsc();
    eprintln!(
        "clock_gettime traps: without vDSO {} ({:?} ns/call), with vDSO {} ({:?} ns/call), invariant TSC {calibrated}",
        trap.hooks.clock_gettime,
        ns_per_call(&trap.stdout),
        fast.hooks.clock_gettime,
        ns_per_call(&fast.stdout),
    );
    if calibrated {
        assert!(
            fast.hooks.clock_gettime < 10,
            "vDSO clock_gettime still trapped {} times",
            fast.hooks.clock_gettime
        );
    }
    assert!(ns_per_call(&fast.stdout).is_some());
    assert!(!fast.hooks.seen.is_empty());
    assert!(trap.hooks.seen.contains(&x86_sys::SYS_CLOCK_GETTIME));
}
