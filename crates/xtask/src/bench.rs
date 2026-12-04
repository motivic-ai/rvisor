//! `cargo xtask bench`: benchmark and scoreboard dispatch.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::util::{flag_value, run_checked};

pub(crate) const STORAGE_BENCHES: [(&str, &str); 3] = [
    ("rvisor-image", "storage_runsc_bench"),
    ("rvisor-warden", "snapshot_runsc_bench"),
    ("rvisor-infra-volume", "volume_workload_bench"),
];

pub(crate) fn build_storage_bench_cargo_args(pkg: &str, bench: &str, no_run: bool) -> Vec<String> {
    let mut args = vec![
        "bench".to_owned(),
        "-p".to_owned(),
        pkg.to_owned(),
        "--bench".to_owned(),
        bench.to_owned(),
    ];
    if no_run {
        args.push("--no-run".to_owned());
    }
    args
}

pub(crate) fn build_bench_cargo_args(args: &[String]) -> Vec<String> {
    let mut cargo_args: Vec<String> = match args.first().map(String::as_str) {
        Some("des") => vec![
            "bench".to_owned(),
            "-p".to_owned(),
            "rvisor-infra-autoscaler".to_owned(),
            "--bench".to_owned(),
            "des_backtest".to_owned(),
        ],
        Some("net") => vec![
            "bench".to_owned(),
            "-p".to_owned(),
            "rvisor-infra-edge".to_owned(),
            "--bench".to_owned(),
            "guest_tcp_3col".to_owned(),
        ],
        Some("hooks") => vec![
            "bench".to_owned(),
            "-p".to_owned(),
            "rvisor-infra-scheduler".to_owned(),
            "--bench".to_owned(),
            "hook_chain".to_owned(),
        ],
        _ => {
            let mut out = vec![
                "run".to_owned(),
                "--release".to_owned(),
                "-p".to_owned(),
                "rvisor-bench".to_owned(),
                "--".to_owned(),
            ];
            out.extend(args.iter().cloned());
            return out;
        }
    };
    let trailing = if args.get(1).map(String::as_str) == Some("--") {
        &args[2..]
    } else {
        &args[1..]
    };
    if !trailing.is_empty() {
        cargo_args.push("--".to_owned());
        cargo_args.extend(trailing.iter().cloned());
    }
    cargo_args
}

pub(crate) fn cmd_bench(root: &Path, args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: cargo xtask bench <name> [args...] (try `cargo xtask bench list` or `cargo xtask bench join`)".into());
    }
    if args[0] == "storage" {
        return bench_storage(root, &args[1..]);
    }
    if args[0] == "create"
        || (args[0] == "snapshot"
            && !args[1..].iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--skip-rvisor" | "--bin-dir" | "--warden-bin" | "-h" | "--help"
                ) || a.starts_with("--bin-dir=")
                    || a.starts_with("--warden-bin=")
            }))
    {
        let mut build = Command::new("cargo");
        build.current_dir(root).args([
            "build",
            "--release",
            "-p",
            "rvisor-infra-scheduler",
            "-p",
            "rvisor-infra-api",
            "-p",
            "rvisor-worker",
            "-p",
            "rvisor-warden",
        ]);
        run_checked(&mut build, "build control-plane bench binaries (--release)")?;
    } else if args[0] == "drain"
        && !args[1..].iter().any(|a| a == "-h" || a == "--help")
        && flag_value(&args[1..], "--worker").is_some_and(|w| w.eq_ignore_ascii_case("real"))
        && flag_value(&args[1..], "--bin-dir").is_none()
    {
        let mut build = Command::new("cargo");
        build.current_dir(root).args([
            "build",
            "--release",
            "-p",
            "rvisor-worker",
            "-p",
            "rvisor-warden",
        ]);
        run_checked(&mut build, "build drain-bench binaries (--release)")?;
    } else if args[0] == "gpu" || args[0] == "gpu-snapshot" || args[0] == "gpu-parity" {
        let pkgs = gpu_bench_packages(&args[0], &args[1..], host_has_nvidia_gpu());
        if !pkgs.is_empty() {
            let mut build = Command::new("cargo");
            build.current_dir(root).args(["build", "--release"]);
            for pkg in pkgs {
                build.args(["-p", pkg]);
            }
            run_checked(&mut build, "build gpu-bench binaries (--release)")?;
        }
    }
    let cargo_args = build_bench_cargo_args(args);
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root).args(&cargo_args);
    run_checked(&mut cmd, "cargo xtask bench (--release)")
}

pub(crate) fn select_storage_benches(
    args: &[String],
) -> Result<Vec<(&'static str, &'static str)>, String> {
    if args.is_empty() {
        return Ok(STORAGE_BENCHES.to_vec());
    }
    let valid_names = STORAGE_BENCHES
        .iter()
        .map(|(_, test)| *test)
        .collect::<Vec<_>>()
        .join("|");
    let mut selected = Vec::with_capacity(args.len());
    for arg in args {
        let Some(&entry) = STORAGE_BENCHES.iter().find(|(_, test)| *test == arg) else {
            return Err(format!(
                "unknown storage bench `{arg}`; usage: cargo xtask bench storage [{valid_names}] (omit to run all)"
            ));
        };
        if !selected.contains(&entry) {
            selected.push(entry);
        }
    }
    Ok(selected)
}

fn bench_storage(root: &Path, args: &[String]) -> Result<(), String> {
    let benches = select_storage_benches(args)?;
    let mut failed = Vec::new();
    for (pkg, bench) in benches {
        let build_args = build_storage_bench_cargo_args(pkg, bench, true);
        let run_args = build_storage_bench_cargo_args(pkg, bench, false);
        let mut build = Command::new("cargo");
        build.current_dir(root).args(&build_args);
        let mut run = Command::new("timeout");
        run.current_dir(root)
            .args(["1800", "cargo"])
            .args(&run_args);
        let result = run_checked(&mut build, &format!("build {bench} (--bench)")).and_then(|()| {
            match run.status() {
                Ok(s) if s.success() => Ok(()),
                Ok(s) if s.code() == Some(124) => Err(format!("{bench} timed out after 1800 s")),
                Ok(s) => Err(format!("{bench} failed ({s})")),
                Err(e) => Err(format!("failed to spawn `timeout` for {bench}: {e}")),
            }
        });
        if let Err(e) = result {
            eprintln!("{e}");
            failed.push(bench);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "cargo xtask bench storage: failed: {}",
            failed.join(", ")
        ))
    }
}

fn host_has_nvidia_gpu() -> bool {
    Path::new("/dev/nvidiactl").exists()
        && fs::read_to_string("/sys/module/nvidia/version").is_ok_and(|s| !s.trim().is_empty())
}

pub(crate) fn gpu_bench_packages(
    subcmd: &str,
    args: &[String],
    has_nvidia_gpu: bool,
) -> Vec<&'static str> {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "--self-test"))
    {
        return Vec::new();
    }
    let has_opt = |name: &str| flag_value(args, name).is_some();
    let mut pkgs = Vec::new();
    match subcmd {
        "gpu" if !has_nvidia_gpu => {}
        "gpu" => {
            let wants_ckpt = flag_value(args, "--workloads").is_some_and(|w| {
                w.split(',').any(|tok| {
                    matches!(
                        tok.trim().to_ascii_lowercase().as_str(),
                        "ckpt_cycle" | "ckpt-cycle"
                    )
                })
            });
            if !has_opt("--warden-bin") {
                pkgs.push("rvisor-warden");
            }
            if !has_opt("--broker-bin") || wants_ckpt {
                pkgs.push("rvisor-warden-gpuio");
            }
            if !has_opt("--image") && !has_opt("--rootfs") {
                pkgs.push("rvisor-image");
            }
        }
        "gpu-parity" if has_nvidia_gpu => {
            pkgs.extend(["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]);
        }
        "gpu-snapshot" if !has_nvidia_gpu => {}
        "gpu-snapshot" => {
            let uses_builtin_control = !has_opt("--cuda-probe") || !has_opt("--uvm-probe");
            if !has_opt("--warden") && !has_opt("--warden-bin") {
                pkgs.push("rvisor-warden");
            }
            if (!has_opt("--gpuio-broker") && !has_opt("--broker-bin")) || uses_builtin_control {
                pkgs.push("rvisor-warden-gpuio");
            }
            pkgs.push("rvisor-image");
        }
        _ => {}
    }
    pkgs
}
