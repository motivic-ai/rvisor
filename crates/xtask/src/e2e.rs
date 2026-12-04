//! `cargo xtask e2e`: Python SDK unit tests, `rvisor-bench` Python unit tests, and `e2e/run_e2e.py`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::local_stack::build_local_stack_bins;
use crate::util::{flag_value, run_checked};

/// Discover every immediate subdirectory of `crates/rvisor-bench/` that contains at least one
/// `test_*.py` file, returned in sorted order for deterministic test execution.
pub(crate) fn discover_bench_python_test_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    let bench_dir = root.join("crates").join("rvisor-bench");
    if !bench_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    let entries = fs::read_dir(&bench_dir)
        .map_err(|e| format!("failed to read {}: {e}", bench_dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|e| format!("failed to read entry in {}: {e}", bench_dir.display()))?
            .path();
        if !path.is_dir() {
            continue;
        }
        let has_tests = fs::read_dir(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?
            .filter_map(|e| e.ok())
            .any(|e| {
                e.path().is_file()
                    && e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("test_") && n.ends_with(".py"))
            });
        if has_tests {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

pub(crate) fn cmd_e2e(root: &Path, args: &[String]) -> Result<(), String> {
    let sdk_src = root.join("python").join("src");
    let pythonpath = match env::var("PYTHONPATH") {
        Ok(existing) if !existing.is_empty() => format!("{}:{existing}", sdk_src.display()),
        _ => sdk_src.display().to_string(),
    };

    let mut no_build = false;
    let mut forwarded = Vec::with_capacity(args.len());
    for arg in args {
        if arg == "--no-build" {
            no_build = true;
        } else {
            forwarded.push(arg.clone());
        }
    }
    let is_help = forwarded.iter().any(|a| a == "-h" || a == "--help");

    // 0. If `--local-stack` is requested, ensure fresh local-stack binaries exist before running.
    if !no_build && !is_help && forwarded.iter().any(|a| a == "--local-stack") {
        let is_sim =
            flag_value(&forwarded, "--local-mode").is_some_and(|m| m.eq_ignore_ascii_case("sim"));
        let include_warden = flag_value(&forwarded, "--worker")
            .is_some_and(|w| w.eq_ignore_ascii_case("real") || w.eq_ignore_ascii_case("warden"));
        if !is_sim {
            build_local_stack_bins(root, include_warden, false)?;
        } else {
            run_checked(
                Command::new("cargo").current_dir(root).args([
                    "build",
                    "--bin",
                    "rvisor",
                    "--bin",
                    "rvisor-infra-data",
                ]),
                "build rvisor and rvisor-infra-data binaries",
            )?;
        }
    }

    // 1. Always verify Python SDK and rvisor-bench Python unit tests first (skip for --help).
    if !is_help {
        println!("==> Running Python SDK unit tests");
        run_checked(
            Command::new("python3")
                .current_dir(root)
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .env("PYTHONPATH", &pythonpath)
                .args(["-m", "unittest", "discover", "-s", "python/tests", "-v"]),
            "python SDK unit tests",
        )?;
        for test_dir in discover_bench_python_test_dirs(root)? {
            let rel = test_dir.strip_prefix(root).unwrap_or(&test_dir);
            let label = format!("bench python unit tests ({})", rel.display());
            println!("==> Running {label}");
            run_checked(
                Command::new("python3")
                    .current_dir(root)
                    .env("PYTHONDONTWRITEBYTECODE", "1")
                    .env("PYTHONPATH", &pythonpath)
                    .args(["-m", "unittest", "discover", "-s"])
                    .arg(rel)
                    .args(["-p", "test_*.py"]),
                &label,
            )?;
        }
    }

    // 2. Run unified e2e suite (defaulting to `--self-test --tier all` when no server URL or args given).
    println!("==> Running unified e2e suite (e2e/run_e2e.py)");
    let mut e2e_cmd = Command::new("python3");
    e2e_cmd
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONPATH", &pythonpath)
        .arg("e2e/run_e2e.py");
    if forwarded.is_empty() {
        let has_env_url = [
            "RVISOR_API_URL",
            "RVISOR_GATEWAY_URL",
            "RVISOR_PLATFORM_GATEWAY_URL",
        ]
        .iter()
        .any(|k| env::var(k).is_ok_and(|v| !v.trim().is_empty()));
        if has_env_url {
            e2e_cmd.args(["--tier", "all"]);
        } else {
            e2e_cmd.args(["--self-test", "--tier", "all"]);
        }
    } else {
        e2e_cmd.args(&forwarded);
    }
    run_checked(&mut e2e_cmd, "e2e/run_e2e.py")
}
