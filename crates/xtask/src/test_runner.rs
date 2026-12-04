//! `cargo xtask test`, `linux-test`, and `conform` commands.

use std::env;
use std::path::Path;
use std::process::Command;

use crate::fixtures::{FixtureDirs, build_fixtures, ubuntu_fixture_dir};
use crate::util::{DEV_IMAGE_TAG, ensure_dev_image, run_checked, shell_escape};

pub(crate) fn build_cargo_test_args(
    root: &Path,
    crate_name: &str,
    filters: &[String],
) -> Vec<String> {
    let mut cargo_args = vec!["test".to_owned(), "-p".to_owned(), crate_name.to_owned()];
    let mut test_binary_args = vec!["--include-ignored".to_owned()];

    let mut i = 0;
    while i < filters.len() {
        let arg = &filters[i];
        if arg == "--test" {
            cargo_args.push(arg.clone());
            if let Some(next) = filters.get(i + 1) {
                cargo_args.push(next.clone());
                i += 2;
                continue;
            }
        } else if !arg.starts_with('-')
            && root
                .join("crates")
                .join(crate_name)
                .join("tests")
                .join(format!("{arg}.rs"))
                .is_file()
        {
            cargo_args.push("--test".to_owned());
            cargo_args.push(arg.clone());
        } else {
            test_binary_args.push(arg.clone());
        }
        i += 1;
    }

    cargo_args.push("--".to_owned());
    cargo_args.extend(test_binary_args);
    cargo_args
}

pub(crate) fn cmd_test(root: &Path, args: &[String]) -> Result<(), String> {
    let Some(crate_name) = args.first() else {
        return Err("usage: cargo xtask test <crate> [filter...]".into());
    };
    let filters = &args[1..];
    let fixtures = ensure_fixtures_if_needed(root, crate_name)?;
    ensure_conformance_bins_if_needed(root, crate_name)?;

    let cargo_args = build_cargo_test_args(root, crate_name, filters);
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root).args(&cargo_args);
    if let Some(dirs) = fixtures {
        cmd.env("RVISOR_FIXTURES_DIR", &dirs.arm64);
        if let Some(x86_64_dir) = &dirs.x86_64 {
            cmd.env("RVISOR_X86_64_FIXTURES_DIR", x86_64_dir);
        }
    }
    if let Some(dir) = ubuntu_fixture_dir(root, env::consts::ARCH) {
        cmd.env("RVISOR_UBUNTU_FIXTURE_DIR", dir);
    }

    run_checked(&mut cmd, &format!("cargo test -p {crate_name}"))
}

pub(crate) fn cmd_linux_test(root: &Path, args: &[String]) -> Result<(), String> {
    let mut crate_name: Option<String> = None;
    let mut filters: Vec<String> = Vec::new();
    let mut unconfined = false;
    let mut rebuild = false;

    for arg in args {
        match arg.as_str() {
            "--unconfined" => unconfined = true,
            "--rebuild" => rebuild = true,
            _ if crate_name.is_none() => crate_name = Some(arg.clone()),
            _ => filters.push(arg.clone()),
        }
    }

    let Some(crate_name) = crate_name else {
        return Err(
            "usage: cargo xtask linux-test <crate> [filter...] [--unconfined] [--rebuild]".into(),
        );
    };

    let cargo_args = build_cargo_test_args(root, &crate_name, &filters);

    if cfg!(target_os = "linux") {
        let fixtures = ensure_fixtures_if_needed(root, &crate_name)?;
        ensure_conformance_bins_if_needed(root, &crate_name)?;
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root).args(&cargo_args);
        if let Some(dirs) = fixtures {
            cmd.env("RVISOR_FIXTURES_DIR", &dirs.arm64);
            if let Some(x86_64_dir) = &dirs.x86_64 {
                cmd.env("RVISOR_X86_64_FIXTURES_DIR", x86_64_dir);
            }
        }
        if let Some(dir) = ubuntu_fixture_dir(root, env::consts::ARCH) {
            cmd.env("RVISOR_UBUNTU_FIXTURE_DIR", dir);
        }
        return run_checked(&mut cmd, &format!("native linux test -p {crate_name}"));
    }

    if cfg!(target_os = "macos") {
        ensure_dev_image(root, rebuild)?;
        let fixtures_host = ensure_fixtures_if_needed(root, &crate_name)?;

        let mut docker = Command::new("docker");
        docker.current_dir(root).args([
            "run",
            "--rm",
            "--platform",
            "linux/arm64",
            "-v",
            &format!("{}:/work", root.display()),
            "-w",
            "/work",
            "-e",
            "CARGO_TARGET_DIR=/work/target/linux-arm64",
        ]);
        if let Some(dirs) = &fixtures_host {
            docker.args([
                "-e",
                "RVISOR_FIXTURES_DIR=/work/target/fixtures/aarch64-linux-musl",
            ]);
            if dirs.x86_64.is_some() {
                docker.args([
                    "-e",
                    "RVISOR_X86_64_FIXTURES_DIR=/work/target/fixtures/x86_64-linux-musl",
                ]);
            }
        }
        if ubuntu_fixture_dir(root, "aarch64").is_some() {
            docker.args([
                "-e",
                "RVISOR_UBUNTU_FIXTURE_DIR=/work/target/fixtures/aarch64-linux-gnu",
            ]);
        }
        if unconfined {
            docker.args(["--security-opt", "seccomp=unconfined"]);
        }
        if crate_name == "rvisor-conformance" {
            let mut sh_cmd = String::from(
                "cargo build -p rvisor-warden -p rvisor-worker -p rvisor-infra-api -p rvisor-infra-scheduler && cargo",
            );
            for arg in &cargo_args {
                sh_cmd.push(' ');
                sh_cmd.push_str(&shell_escape(arg));
            }
            docker.arg(DEV_IMAGE_TAG).args(["sh", "-c", &sh_cmd]);
        } else {
            docker.arg(DEV_IMAGE_TAG).arg("cargo").args(&cargo_args);
        }

        return run_checked(&mut docker, &format!("docker linux-test -p {crate_name}"));
    }

    Err(format!(
        "linux-test is only supported on Linux and macOS hosts (current OS: {})",
        env::consts::OS
    ))
}

pub(crate) fn cmd_conform(root: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["run", "--release", "-p", "rvisor-conformance", "--"])
        .args(args);
    run_checked(&mut cmd, "cargo xtask conform (--release)")
}

fn ensure_fixtures_if_needed(root: &Path, crate_name: &str) -> Result<Option<FixtureDirs>, String> {
    let needs_fixtures = matches!(
        crate_name,
        "rvisor-kernel-platform" | "rvisor-kernel-sys" | "rvisor-warden" | "rvisor-conformance"
    );
    if needs_fixtures {
        Ok(Some(build_fixtures(root)?))
    } else {
        Ok(None)
    }
}

fn ensure_conformance_bins_if_needed(root: &Path, crate_name: &str) -> Result<(), String> {
    if crate_name != "rvisor-conformance" {
        return Ok(());
    }
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root).args([
        "build",
        "-p",
        "rvisor-warden",
        "-p",
        "rvisor-worker",
        "-p",
        "rvisor-infra-api",
        "-p",
        "rvisor-infra-scheduler",
    ]);
    run_checked(&mut cmd, "build conformance sibling binaries")
}
