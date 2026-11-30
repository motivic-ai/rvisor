#![forbid(unsafe_code)]

//! Guest-side cost of `clock_gettime(CLOCK_MONOTONIC)` in a static musl guest:
//! natively on the host kernel vs under `rvisor-warden` on each native backend (the
//! default on arm64; `SeccompTrap`, `Ptrace` and `Kvm` when accessible on x86-64) vs
//! `runsc --platform=systrap` when it is on `PATH`, each through musl's vDSO path and
//! as a raw syscall, five back-to-back trials.
//!
//! `cargo bench -p rvisor-warden --bench vdso_clock` (Linux arm64 and x86-64).

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
#[path = "../tests/support/guest.rs"]
mod guest;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn main() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::Duration;

    use guest::{ConsoleGuard, TempDir, boot, field, vdso_clock_elf};
    use rvisor_kernel_sys::TaskExit;
    use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};

    const TRIALS: usize = 5;
    const VDSO_CALLS: &str = "2000000";
    const NATIVE_SYSCALLS: &str = "200000";
    const TRAP_SYSCALLS: &str = "20000";

    enum Runner {
        Native,
        Warden(PlatformBackend),
        Runsc,
    }

    let elf = vdso_clock_elf();
    let dir = TempDir::new("rvisor-vdso-bench");
    let exe = dir.0.join("vdso-clock");
    std::fs::write(&exe, &elf).expect("write fixture");
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let guard = ConsoleGuard::install();

    let ns_per_call = |line: &str| field(line, "total_ns") as f64 / field(line, "calls") as f64;
    let external = |cmd: &mut Command, args: &[&str]| -> (f64, u64) {
        let out = cmd.args(args).output().expect("run guest binary");
        let line = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success() && line.starts_with("ok "), "{line:?}");
        (ns_per_call(&line), 0)
    };
    let warden = |backend: PlatformBackend, args: &[&str]| -> (f64, u64) {
        guard.console.clear();
        let mut sb = RunningSandbox::launch_on_backend(backend, boot(&elf, args)).expect("launch");
        let comp = sb
            .recv_completion_timeout(Duration::from_secs(120))
            .expect("guest exits");
        let line = guard.console.text();
        assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)), "{line:?}");
        (ns_per_call(&line), comp.stats.expect("stats").syscalls)
    };

    let mut cases: Vec<(String, Runner, [&str; 2])> = vec![
        (
            "native Linux, musl vDSO".into(),
            Runner::Native,
            ["libc", VDSO_CALLS],
        ),
        (
            "native Linux, raw syscall".into(),
            Runner::Native,
            ["syscall", NATIVE_SYSCALLS],
        ),
    ];
    let mut backends = vec![("default", PlatformBackend::Auto)];
    if cfg!(target_arch = "x86_64") {
        backends = vec![
            ("systrap", PlatformBackend::SeccompTrap),
            ("ptrace", PlatformBackend::Ptrace),
        ];
        let kvm = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm");
        if kvm.is_ok() {
            backends.push(("kvm", PlatformBackend::Kvm));
        }
    }
    for (name, backend) in backends {
        cases.push((
            format!("rvisor-warden {name}, musl vDSO"),
            Runner::Warden(backend),
            ["libc", VDSO_CALLS],
        ));
        cases.push((
            format!("rvisor-warden {name}, raw syscall"),
            Runner::Warden(backend),
            ["syscall", TRAP_SYSCALLS],
        ));
    }
    let runsc = Command::new("runsc").arg("--version").output();
    if let Some(out) = runsc.ok().filter(|o| o.status.success()) {
        let version = String::from_utf8_lossy(&out.stdout).into_owned();
        println!("{}", version.lines().next().unwrap_or("runsc"));
        cases.push((
            "runsc systrap, musl vDSO".into(),
            Runner::Runsc,
            ["libc", VDSO_CALLS],
        ));
        cases.push((
            "runsc systrap, raw syscall".into(),
            Runner::Runsc,
            ["syscall", TRAP_SYSCALLS],
        ));
    } else {
        println!("runsc: not on PATH, its rows are skipped");
    }

    let mut samples = vec![Vec::new(); cases.len()];
    println!(
        "vdso_clock: {TRIALS} trials; vDSO {VDSO_CALLS} calls, syscall {NATIVE_SYSCALLS} native / {TRAP_SYSCALLS} sandboxed"
    );
    for trial in 1..=TRIALS {
        for (i, (name, runner, args)) in cases.iter().enumerate() {
            let (ns, exits) = match runner {
                Runner::Native => external(&mut Command::new(&exe), args),
                Runner::Warden(backend) => warden(*backend, args),
                Runner::Runsc => external(
                    Command::new("runsc")
                        .args(["--rootless", "--network=none", "--platform=systrap", "do"])
                        .arg(&exe),
                    args,
                ),
            };
            println!(
                "trial {trial}: {name:<36} {ns:>12.2} ns/call  (run-loop syscall exits: {exits})"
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

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
)))]
fn main() {
    println!("vdso_clock: skipped (needs Linux arm64 or x86-64)");
}
