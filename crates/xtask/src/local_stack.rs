//! `cargo xtask local-stack`: build fresh binaries and run `rvisor local <up|smoke>`.

use std::env;
use std::path::Path;
use std::process::Command;

use crate::fixtures::{MuslArch, build_musl_fixtures, ubuntu_fixture_dir};
use crate::util::{flag_value, run_checked};

pub(crate) fn build_local_stack_bins(
    root: &Path,
    include_warden: bool,
    release: bool,
) -> Result<(), String> {
    let mut build = Command::new("cargo");
    build.current_dir(root).args([
        "build",
        "--bin",
        "rvisor",
        "--bin",
        "rvisor-infra-api",
        "--bin",
        "rvisor-infra-scheduler",
        "--bin",
        "rvisor-bench",
        "--bin",
        "rvisor-infra-data",
    ]);
    if include_warden {
        build.args(["--bin", "rvisor-worker", "--bin", "rvisor-warden"]);
    }
    build.args(release.then_some("--release"));
    println!("==> Building fresh local-stack binaries");
    run_checked(&mut build, "build local-stack binaries")?;
    if include_warden {
        // `rvisor local up --worker real` seeds these guests into the worker blob dir.
        let arch = if cfg!(target_arch = "aarch64") {
            MuslArch::Arm64
        } else {
            MuslArch::X86_64
        };
        let dir = build_musl_fixtures(root, arch)?;
        println!("==> Built real-worker guest fixtures in {}", dir.display());
    }
    Ok(())
}

pub(crate) fn cmd_local_stack(root: &Path, args: &[String]) -> Result<(), String> {
    if matches!(
        args.first().map(String::as_str),
        Some("-h" | "--help" | "help")
    ) {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root)
            .args(["run", "-p", "rvisor", "--", "local", "--help"]);
        return run_checked(&mut cmd, "cargo xtask local-stack --help");
    }
    let (subcmd, rest) = match args.first().map(String::as_str) {
        Some("up") => ("up", &args[1..]),
        Some("smoke") => ("smoke", &args[1..]),
        _ => ("up", args),
    };

    let mut no_build = false;
    let mut release = false;
    let mut forwarded = Vec::with_capacity(rest.len());
    for arg in rest {
        match arg.as_str() {
            "--no-build" => no_build = true,
            "--release" => release = true,
            _ => forwarded.push(arg.clone()),
        }
    }

    let is_sim = flag_value(&forwarded, "--mode").is_some_and(|m| m.eq_ignore_ascii_case("sim"));
    let is_help = forwarded
        .iter()
        .any(|a| a == "-h" || a == "--help" || a == "help");
    if !no_build && !is_sim && !is_help {
        let include_warden =
            !flag_value(&forwarded, "--worker").is_some_and(|w| w.eq_ignore_ascii_case("null"));
        build_local_stack_bins(root, include_warden, release)?;
    }

    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["run", "-p", "rvisor"])
        .args(release.then_some("--release"))
        .args(["--", "local", subcmd])
        .args(&forwarded);
    if let Some(dir) = ubuntu_fixture_dir(root, env::consts::ARCH) {
        cmd.env("RVISOR_UBUNTU_FIXTURE_DIR", dir);
    }
    run_checked(&mut cmd, "cargo xtask local-stack")
}
