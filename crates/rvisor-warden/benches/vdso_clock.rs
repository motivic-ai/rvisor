#![forbid(unsafe_code)]

//! Guest-side cost of `clock_gettime(CLOCK_MONOTONIC)` in a static musl guest:
//! natively on the host kernel vs under `rvisor-warden` (default backend), each
//! through musl's vDSO path and as a raw syscall, five back-to-back trials.
//!
//! `cargo bench -p rvisor-warden --bench vdso_clock` (Linux arm64 only).

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[path = "../tests/support/guest.rs"]
mod guest;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::Duration;

    use guest::{ConsoleGuard, TempDir, boot, field, vdso_clock_elf};
    use rvisor_kernel_sys::TaskExit;
    use rvisor_warden::runtime::RunningSandbox;

    const TRIALS: usize = 5;
    const VDSO_CALLS: &str = "2000000";
    const NATIVE_SYSCALLS: &str = "200000";
    const WARDEN_SYSCALLS: &str = "20000";

    let elf = vdso_clock_elf();
    let dir = TempDir::new("rvisor-vdso-bench");
    let exe = dir.0.join("vdso-clock");
    std::fs::write(&exe, &elf).expect("write fixture");
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let guard = ConsoleGuard::install();

    let ns_per_call = |line: &str| field(line, "total_ns") as f64 / field(line, "calls") as f64;
    let native = |args: &[&str]| -> (f64, u64) {
        let out = Command::new(&exe).args(args).output().expect("run native");
        let line = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success() && line.starts_with("ok "), "{line:?}");
        (ns_per_call(&line), 0)
    };
    let warden = |args: &[&str]| -> (f64, u64) {
        guard.console.clear();
        let mut sb = RunningSandbox::launch_native(boot(&elf, args)).expect("launch");
        let comp = sb
            .recv_completion_timeout(Duration::from_secs(120))
            .expect("guest exits");
        let line = guard.console.text();
        assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)), "{line:?}");
        (ns_per_call(&line), comp.stats.expect("stats").syscalls)
    };

    let cases: [(&str, bool, [&str; 2]); 4] = [
        ("native Linux, musl vDSO", false, ["libc", VDSO_CALLS]),
        (
            "native Linux, raw syscall",
            false,
            ["syscall", NATIVE_SYSCALLS],
        ),
        ("rvisor-warden, musl vDSO", true, ["libc", VDSO_CALLS]),
        (
            "rvisor-warden, raw syscall",
            true,
            ["syscall", WARDEN_SYSCALLS],
        ),
    ];
    let mut samples = vec![Vec::new(); cases.len()];
    println!(
        "vdso_clock: {TRIALS} trials; vDSO {VDSO_CALLS} calls, syscall {NATIVE_SYSCALLS} native / {WARDEN_SYSCALLS} warden"
    );
    for trial in 1..=TRIALS {
        for (i, (name, in_warden, args)) in cases.iter().enumerate() {
            let (ns, exits) = if *in_warden {
                warden(args)
            } else {
                native(args)
            };
            println!(
                "trial {trial}: {name:<28} {ns:>12.2} ns/call  (run-loop syscall exits: {exits})"
            );
            samples[i].push(ns);
        }
    }
    println!();
    println!("| case | median ns/call | min | max |");
    println!("|---|---|---|---|");
    for ((name, _, _), s) in cases.iter().zip(samples.iter_mut()) {
        s.sort_by(f64::total_cmp);
        println!(
            "| {name} | {:.2} | {:.2} | {:.2} |",
            s[s.len() / 2],
            s[0],
            s[s.len() - 1]
        );
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn main() {
    println!("vdso_clock: skipped (needs Linux arm64)");
}
