#![forbid(unsafe_code)]

//! Repository automation tool (`cargo xtask <command>`).
//!
//! Commands:
//! - `check`: policy checks, rustfmt, workspace check, and clippy `-D warnings`
//! - `test <crate> [filter...]`: runs unit tests and acceptance tests (`--include-ignored`)
//! - `linux-test <crate> [filter...] [--unconfined] [--rebuild]`: runs `<crate>`'s tests on Linux
//!   (natively on Linux; inside the arm64 Linux dev container on macOS)
//! - `conform [args...]`: runs the conformance harness (`rvisor-conformance`, release build)
//! - `bench <name> [args...]`: runs benchmarks and scoreboards (`rvisor-bench`, release build);
//!   `bench des [args...]` runs `cargo bench -p rvisor-infra-autoscaler --bench des_backtest`;
//!   `bench hooks [args...]` runs `cargo bench -p rvisor-infra-scheduler --bench hook_chain`;
//!   `bench net` runs `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col`;
//!   `bench storage [suite...]` runs the storage swath's `storage_runsc_bench` (rootfs/volume),
//!   `snapshot_runsc_bench` (snapshot), and `v7_workload_bench` (shared-volume V7) harnesses
//! - `local-stack [args...]`: runs the one-command local stack (`rvisor local up`)
//! - `e2e [args...]`: runs the Python SDK and bench workload unit tests and `e2e/run_e2e.py`
//! - `fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path|built>] [--vivid-initrd]`: builds the
//!   musl-static gate test binaries under `target/fixtures/` and fetches a pinned static musl
//!   `busybox`; `--ubuntu` also fetches and unpacks a pinned Ubuntu 24.04 root filesystem;
//!   `--vivid` builds the x86-64 and/or arm64 Vivid guest kernel (`vmlinux`/`bzImage` on x86-64,
//!   `Image` on arm64, plus `kernel.config`), 64 MiB ext4 root filesystem (`rootfs.ext4`, with
//!   optional static agent from a path or built for the selected musl target), and `MANIFEST` under `target/fixtures/x86_64-vivid/` and
//!   `target/fixtures/arm64-vivid/` (choices and costs in `BENCHMARKS.md`)
//! - `gpu-checkpoint [--arch x86_64|arm64] [--out <path>] [--check-only <binary>] [--no-self-test]`:
//!   builds `rvisor-gpu-checkpoint` inside the pinned `GLIBC_2.28` container and audits its
//!   `DT_NEEDED` allow-list and `GLIBC_*` symbol-version floor (or audits an existing binary with
//!   `--check-only`)
//! - `-V`, `--version`, `version`: prints the `vN` binary version tag (`xtask v1`)

mod gpu_checkpoint;
mod newc;
mod untar;
mod vivid_fixture;

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// Mirrors `rvisor_protocol::BINARY_VERSION_TAG` so `xtask` stays dependency-free for instant
/// bootstrap; drift against `crates/rvisor-protocol/src/lib.rs` is caught by `verify_repo_policies`
/// and unit tests.
const BINARY_VERSION_TAG: &str = "v1";

const DEV_IMAGE_TAG: &str = "rvisor-dev:arm64";
const DEV_DOCKERFILE: &str = "docker/dev.Dockerfile";
const MUSL_ARM64_TARGET: &str = "aarch64-unknown-linux-musl";
const MUSL_X86_64_TARGET: &str = "x86_64-unknown-linux-musl";

/// Alpine's `busybox-static` from v3.21, unmodified. Alpine's mirror keeps only the newest
/// revision of a package, so the two pinned files are kept with their source in a pre-release of
/// this repository, and the mirror is the second source for the same bytes.
const BUSYBOX_RELEASE_URL: &str =
    "https://github.com/motivic-ai/rvisor/releases/download/fixtures-busybox-1.37.0-r15";
const BUSYBOX_APK_URL: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.21/main";
const BUSYBOX_APK: &str = "busybox-static-1.37.0-r15.apk";
const BUSYBOX_APK_SHA256_AARCH64: &str =
    "47e3f057ab7742f95245a61d9bd0908f67bcb5660777b9dbab03de1c8eb51b76";
const BUSYBOX_APK_SHA256_X86_64: &str =
    "70b3e33622ef605102f3d0d589ff8bc3aa7f7b10438348f7e78b867225f5f92c";
/// Canonical's `ubuntu-base` tarball for 24.04.5, the last point release Canonical plans for 24.04.
const UBUNTU_BASE_URL: &str = "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release";
const UBUNTU_BASE_SHA256_ARM64: &str =
    "a91d5a93010193712d346d761372b7c9db6dfcf093893161c64ca107f05914f2";
const UBUNTU_BASE_SHA256_AMD64: &str =
    "e77b6f10c2590cef872b33ee9f635a0e3fd1f57fb074c0e52b5c7f56147a0c86";
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

/// Crates permitted to contain `unsafe` code (repo rule 4).
const UNSAFE_ALLOWLIST: &[&str] = &[
    "rvisor-kernel-table",
    "rvisor-kernel-frames",
    "rvisor-kernel-platform",
    "rvisor-ring",
    "rvisor-warden-gpuio",
];

/// Kernel crates subject to Rule H1 (must not depend on `rvisor-kernel-platform`).
const KERNEL_H1_CRATES: &[&str] = &[
    "rvisor-kernel-abi",
    "rvisor-kernel-arch",
    "rvisor-kernel-core",
    "rvisor-kernel-table",
    "rvisor-kernel-frames",
    "rvisor-kernel-task",
    "rvisor-kernel-mm",
    "rvisor-kernel-fs",
    "rvisor-kernel-net",
    "rvisor-kernel-sys",
];

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        std::process::exit(2);
    };

    let root = workspace_root();
    let result = match cmd {
        "check" => cmd_check(&root),
        "test" => cmd_test(&root, &args[1..]),
        "linux-test" => cmd_linux_test(&root, &args[1..]),
        "conform" => cmd_conform(&root, &args[1..]),
        "bench" => cmd_bench(&root, &args[1..]),
        "local-stack" => cmd_local_stack(&root, &args[1..]),
        "e2e" => cmd_e2e(&root, &args[1..]),
        "fixtures" => cmd_fixtures(&root, &args[1..]),
        "gpu-checkpoint" => gpu_checkpoint::cmd_gpu_checkpoint(&root, &args[1..]),
        "-V" | "--version" | "version" => {
            println!("xtask {BINARY_VERSION_TAG}");
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!(
            "unknown xtask command `{other}` (run `cargo xtask --help`)"
        )),
    };

    if let Err(err) = result {
        eprintln!("xtask error: {err}");
        std::process::exit(1);
    }
}

fn print_usage() {
    eprintln!(
        "Usage: cargo xtask <command> [args...]\n\n\
         Commands:\n\
         \x20 check                                  Run repo policy checks, rustfmt, check, and clippy\n\
         \x20 test <crate> [filter...]               Run <crate>'s tests including acceptance tests\n\
         \x20 linux-test <crate> [filter...] [--unconfined] [--rebuild]\n\
         \x20                                        Run <crate>'s tests on Linux (native or arm64 dev container)\n\
         \x20 conform [args...]                      Run conformance suite in release mode (rvisor-conformance)\n\
         \x20 bench <name> [args...]                 Run benchmark or scoreboard in release mode (e.g. `bench join`)\n\
         \x20 bench des [args...]                    Run the autoscaler DES backtester bench (`des_backtest`)\n\
         \x20 bench hooks [args...]                  Run the scheduler hook chain scaling bench (`hook_chain`)\n\
         \x20 bench net [args...]                    Run the network swath's guest TCP bench (`guest_tcp_3col`)\n\
         \x20 bench storage [suite...]               Run the storage swath's benches (rootfs/volume, snapshot, shared-volume V7)\n\
         \x20 local-stack [up|smoke] [--no-build] [--release] [args...]\n\
         \x20                                        Build fresh binaries and run `rvisor local <up|smoke>`\n\
         \x20 e2e [--no-build] [args...]             Run Python SDK unit tests and `e2e/run_e2e.py`\n\
         \x20 fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path|built>] [--vivid-initrd]\n\
         \x20                                        Build musl-static gate test fixtures; with --ubuntu, also\n\
         \x20                                        fetch and unpack the pinned Ubuntu 24.04 root filesystem;\n\
         \x20                                        with --vivid, build the x86-64 and/or arm64 Vivid guest kernel\n\
         \x20                                        and rootfs (`target/fixtures/{{x86_64,arm64}}-vivid/`)\n\
         \x20 gpu-checkpoint [--arch x86_64|arm64] [--out <path>] [--check-only <binary>] [--no-self-test]\n\
         \x20                                        Build `rvisor-gpu-checkpoint` against GLIBC 2.28 and audit ELF symbols\n\
         \x20 -V, --version, version                 Print the `vN` binary version tag"
    );
}

fn workspace_root() -> PathBuf {
    workspace_root_from(
        env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    )
}

/// `cargo run` names the checkout it runs in (`running`); `built` is the checkout this binary
/// was compiled in, which is another one when two checkouts share a target directory.
fn workspace_root_from(running: Option<PathBuf>, built: &Path) -> PathBuf {
    running
        .filter(|dir| dir.ends_with("crates/xtask"))
        .as_deref()
        .unwrap_or(built)
        .parent()
        .and_then(Path::parent)
        .expect("xtask lives under <workspace>/crates/xtask")
        .to_path_buf()
}

fn cmd_check(root: &Path) -> Result<(), String> {
    println!("==> Checking repository crate policies (Rules 1/4/5, Rule H1 DAG, toolchain)");
    verify_repo_policies(root)?;

    println!("==> Checking formatting (cargo fmt --all -- --check)");
    run_checked(
        Command::new("cargo")
            .current_dir(root)
            .args(["fmt", "--all", "--", "--check"]),
        "cargo fmt",
    )?;

    println!("==> Running clippy (cargo clippy --workspace --all-targets -- -D warnings)");
    let clippy = run_checked(
        Command::new("cargo").current_dir(root).args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]),
        "cargo clippy",
    );

    // Clippy has resolved the workspace by now, so a stale lock file has been rewritten. This is
    // reported beside a clippy failure, so that one does not hide the other.
    let lockfile = if lockfile_behind_manifests(root) == Some(true) {
        Err(
            "Cargo.lock is behind the manifests: cargo rewrote it, and no Cargo.toml has an \
             uncommitted change. Commit the Cargo.lock that is now in the tree."
                .to_owned(),
        )
    } else {
        Ok(())
    };
    match (clippy, lockfile) {
        (Err(clippy), Err(lockfile)) => return Err(format!("{clippy}\n{lockfile}")),
        (clippy, lockfile) => clippy.and(lockfile)?,
    }

    println!("==> All checks passed.");
    Ok(())
}

/// Whether `Cargo.lock` has an uncommitted change while no `Cargo.toml` has one (changed, staged or
/// new). With a manifest change pending, a changed lock file is work in progress. `None` when
/// `root` is not the top of a git checkout.
fn lockfile_behind_manifests(root: &Path) -> Option<bool> {
    // Only a repository at `root` itself counts, whatever the directory sits inside and whatever
    // repository the environment names (a git hook sets these).
    let ceiling = fs::canonicalize(root).ok()?.parent()?.to_path_buf();
    let changed = |pathspec: &str| {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_CEILING_DIRECTORIES", &ceiling)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(["status", "--porcelain", "--untracked-files=all", "--"])
            .arg(pathspec)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output.status.success().then_some(!output.stdout.is_empty())
    };
    Some(changed("Cargo.lock")? && !changed(":(glob)**/Cargo.toml")?)
}

fn build_cargo_test_args(root: &Path, crate_name: &str, filters: &[String]) -> Vec<String> {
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

fn cmd_test(root: &Path, args: &[String]) -> Result<(), String> {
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

fn cmd_linux_test(root: &Path, args: &[String]) -> Result<(), String> {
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

fn cmd_conform(root: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["run", "--release", "-p", "rvisor-conformance", "--"])
        .args(args);
    run_checked(&mut cmd, "cargo xtask conform (--release)")
}

fn build_bench_cargo_args(args: &[String]) -> Vec<String> {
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

fn cmd_bench(root: &Path, args: &[String]) -> Result<(), String> {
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

const STORAGE_BENCHES: [(&str, &str); 3] = [
    ("rvisor-image", "storage_runsc_bench"),
    ("rvisor-warden", "snapshot_runsc_bench"),
    ("rvisor-infra-volume", "v7_workload_bench"),
];

fn select_storage_benches(args: &[String]) -> Result<Vec<(&'static str, &'static str)>, String> {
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
    for (pkg, test) in benches {
        let target = ["test", "--release", "-p", pkg, "--test", test];
        let mut build = Command::new("cargo");
        build.current_dir(root).args(target).arg("--no-run");
        let mut run = Command::new("timeout");
        run.current_dir(root)
            .args(["1800", "cargo"])
            .args(target)
            .args(["--", "--ignored", "--nocapture", "--test-threads=1"]);
        let result =
            run_checked(&mut build, &format!("build {test} (--release)")).and_then(|()| match run
                .status()
            {
                Ok(s) if s.success() => Ok(()),
                Ok(s) if s.code() == Some(124) => Err(format!("{test} timed out after 1800 s")),
                Ok(s) => Err(format!("{test} failed ({s})")),
                Err(e) => Err(format!("failed to spawn `timeout` for {test}: {e}")),
            });
        if let Err(e) = result {
            eprintln!("{e}");
            failed.push(test);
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

fn gpu_bench_packages(subcmd: &str, args: &[String], has_nvidia_gpu: bool) -> Vec<&'static str> {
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

fn flag_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    let mut last: Option<&'a str> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if let Some(val) = args.get(i + 1) {
                last = Some(val.as_str());
                i += 2;
                continue;
            }
        } else if let Some(val) = args[i].strip_prefix(&prefix) {
            last = Some(val);
        }
        i += 1;
    }
    last
}

fn build_local_stack_bins(root: &Path, include_warden: bool, release: bool) -> Result<(), String> {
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
        let dir = if cfg!(target_arch = "aarch64") {
            build_arm64_fixtures(root)?
        } else {
            build_x86_64_fixtures(root)?
        };
        println!("==> Built real-worker guest fixtures in {}", dir.display());
    }
    Ok(())
}

fn cmd_local_stack(root: &Path, args: &[String]) -> Result<(), String> {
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

fn cmd_e2e(root: &Path, args: &[String]) -> Result<(), String> {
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

    // 1. Always verify Python SDK unit tests first (skip when user asked for --help).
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
        println!("==> Running the root-disk lifecycle workload's unit tests");
        run_checked(
            Command::new("python3")
                .current_dir(root)
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .args([
                    "-m",
                    "unittest",
                    "discover",
                    "-s",
                    "crates/rvisor-bench/root_lifecycle",
                ]),
            "root-disk lifecycle workload unit tests",
        )?;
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

struct FixtureDirs {
    arm64: PathBuf,
    x86_64: Option<PathBuf>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum FixtureArch {
    Arm64,
    X86_64,
    All,
    Auto,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FixtureArgs {
    arch: FixtureArch,
    ubuntu: bool,
    vivid: bool,
    vivid_agent: Option<PathBuf>,
    vivid_initrd: bool,
}

fn parse_fixture_args(args: &[String]) -> Result<FixtureArgs, String> {
    let mut arch = FixtureArch::Auto;
    let mut ubuntu = false;
    let mut vivid = false;
    let mut vivid_initrd = false;
    let mut vivid_agent: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--vivid-agent=") {
            if val.is_empty() {
                return Err("`--vivid-agent` requires a non-empty path".into());
            }
            vivid_agent = Some(PathBuf::from(val));
            i += 1;
            continue;
        }
        match arg {
            "--arch" => {
                i += 1;
                let Some(val) = args.get(i).map(String::as_str) else {
                    return Err("`--arch` requires one of: arm64, x86_64, all".into());
                };
                arch = match val {
                    "arm64" | "aarch64" => FixtureArch::Arm64,
                    "x86_64" | "amd64" => FixtureArch::X86_64,
                    "all" | "both" => FixtureArch::All,
                    other => {
                        return Err(format!(
                            "unknown fixture arch `{other}` (expected arm64, x86_64, or all)"
                        ));
                    }
                };
            }
            "--ubuntu" => ubuntu = true,
            "--vivid" => vivid = true,
            "--vivid-initrd" => vivid_initrd = true,
            "--vivid-agent" => {
                i += 1;
                let Some(val) = args.get(i).map(String::as_str) else {
                    return Err(
                        "`--vivid-agent` requires `built` or a path to a static executable".into(),
                    );
                };
                if val.is_empty() {
                    return Err("`--vivid-agent` requires a non-empty path".into());
                }
                vivid_agent = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!(
                    "unknown `fixtures` argument `{other}` (usage: cargo xtask fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path|built>] [--vivid-initrd])"
                ));
            }
        }
        i += 1;
    }
    if vivid_initrd && !vivid {
        return Err("`--vivid-initrd` requires `--vivid`".into());
    }
    if vivid_agent.is_some() && !vivid {
        return Err("`--vivid-agent` requires `--vivid`".into());
    }
    if arch == FixtureArch::All
        && vivid_agent
            .as_deref()
            .is_some_and(|p| p != Path::new("built"))
    {
        return Err(
            "`--vivid-agent` is a single-architecture executable and cannot be combined with `--arch all` (pass `--arch x86_64` or `--arch arm64`)"
                .into(),
        );
    }
    Ok(FixtureArgs {
        arch,
        ubuntu,
        vivid,
        vivid_agent,
        vivid_initrd,
    })
}

fn ensure_vivid_busybox(
    root: &Path,
    existing_dir: Option<&Path>,
    arch: vivid_fixture::VividArch,
) -> Result<PathBuf, String> {
    if let Some(dir) = existing_dir {
        return Ok(dir.join("busybox"));
    }
    let (dir_name, apk_arch, sha256, machine) = match arch {
        vivid_fixture::VividArch::Arm64 => (
            "aarch64-linux-musl",
            "aarch64",
            BUSYBOX_APK_SHA256_AARCH64,
            EM_AARCH64,
        ),
        vivid_fixture::VividArch::X86_64 => (
            "x86_64-linux-musl",
            "x86_64",
            BUSYBOX_APK_SHA256_X86_64,
            EM_X86_64,
        ),
    };
    let dir = root.join("target").join("fixtures").join(dir_name);
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    fetch_busybox(root, &dir, apk_arch, sha256, machine)?;
    Ok(dir.join("busybox"))
}

fn build_vivid_agent(root: &Path, arch: vivid_fixture::VividArch) -> Result<PathBuf, String> {
    let target = match arch {
        vivid_fixture::VividArch::Arm64 => MUSL_ARM64_TARGET,
        vivid_fixture::VividArch::X86_64 => MUSL_X86_64_TARGET,
    };
    let target_dir = root.join("target");
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args([
            "build",
            "--release",
            "-p",
            "rvisor-guest",
            "--bin",
            "rvisor-vivid-agent",
            "--target",
            target,
            "--target-dir",
        ])
        .arg(&target_dir);
    run_checked(&mut cmd, "build musl-static Vivid guest agent")?;
    Ok(target_dir.join(target).join("release/rvisor-vivid-agent"))
}

fn cmd_fixtures(root: &Path, args: &[String]) -> Result<(), String> {
    let parsed = parse_fixture_args(args)?;
    let vivid_arches = if parsed.vivid {
        vivid_fixture::validate_vivid_arch(parsed.arch, env::consts::OS, env::consts::ARCH)?
    } else {
        &[]
    };
    let (arm64_dir, x86_64_dir) = match parsed.arch {
        FixtureArch::Arm64 => {
            let out_dir = build_arm64_fixtures(root)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                out_dir.display()
            );
            (Some(out_dir), None)
        }
        FixtureArch::X86_64 => {
            let out_dir = build_x86_64_fixtures(root)?;
            println!(
                "==> Built musl-static x86_64 fixtures in {}",
                out_dir.display()
            );
            (None, Some(out_dir))
        }
        FixtureArch::All => {
            let arm_dir = build_arm64_fixtures(root)?;
            let x86_dir = build_x86_64_fixtures(root)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                arm_dir.display()
            );
            println!(
                "==> Built musl-static x86_64 fixtures in {}",
                x86_dir.display()
            );
            (Some(arm_dir), Some(x86_dir))
        }
        FixtureArch::Auto => {
            let dirs = build_fixtures(root)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                dirs.arm64.display()
            );
            if let Some(x86_dir) = &dirs.x86_64 {
                println!(
                    "==> Built musl-static x86_64 fixtures in {}",
                    x86_dir.display()
                );
            } else {
                println!(
                    "==> Skipped x86_64 fixture (`{MUSL_X86_64_TARGET}` not installed; run `rustup target add {MUSL_X86_64_TARGET}` to enable)"
                );
            }
            (Some(dirs.arm64), dirs.x86_64)
        }
    };
    if parsed.ubuntu {
        let arches: &[&str] = match parsed.arch {
            FixtureArch::Arm64 => &["aarch64"],
            FixtureArch::X86_64 => &["x86_64"],
            FixtureArch::All => &["aarch64", "x86_64"],
            FixtureArch::Auto if env::consts::ARCH == "aarch64" => &["aarch64"],
            FixtureArch::Auto => &["x86_64"],
        };
        for arch in arches {
            let dir = fetch_ubuntu(root, arch)?;
            println!(
                "==> Ubuntu 24.04 {arch} `ubuntu-base.tar.gz` and `ubuntu-rootfs/` in {}",
                dir.display()
            );
        }
    }
    for &vivid_arch in vivid_arches {
        let existing_dir = match vivid_arch {
            vivid_fixture::VividArch::Arm64 => arm64_dir.as_deref(),
            vivid_fixture::VividArch::X86_64 => x86_64_dir.as_deref(),
        };
        let busybox_path = ensure_vivid_busybox(root, existing_dir, vivid_arch)?;
        let disk_agent = parsed.vivid_agent.as_deref();
        let build_agent = disk_agent == Some(Path::new("built"));
        let built = (parsed.vivid_initrd || build_agent)
            .then(|| build_vivid_agent(root, vivid_arch))
            .transpose()?;
        let agent = if build_agent {
            built.as_deref()
        } else {
            disk_agent
        };
        let init = built.as_deref().filter(|_| parsed.vivid_initrd);
        let outcome = vivid_fixture::build_vivid(vivid_arch, root, &busybox_path, agent, init)?;
        if outcome.reused {
            println!(
                "==> Reusing cached {} Vivid fixture in {} (stamp and artifact digests verified)",
                vivid_arch.name(),
                outcome.out_dir.display()
            );
        } else {
            println!(
                "==> Built {} Vivid fixture (Linux {}, {}) in {}",
                vivid_arch.name(),
                vivid_fixture::VIVID_KERNEL_VERSION,
                vivid_arch.artifact_names().join(", ")
                    + if parsed.vivid_initrd {
                        ", initrd.cpio"
                    } else {
                        ""
                    },
                outcome.out_dir.display()
            );
        }
    }
    Ok(())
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

fn shell_escape(arg: &str) -> String {
    let mut out = String::from("'");
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn build_fixtures(root: &Path) -> Result<FixtureDirs, String> {
    let installed = installed_rust_targets();
    let arm64 = build_arm64_fixtures_with_targets(root, &installed)?;
    let x86_64 = if installed.iter().any(|t| t == MUSL_X86_64_TARGET) {
        Some(build_x86_64_fixtures_with_targets(root, &installed)?)
    } else if cfg!(target_os = "macos") {
        // Best-effort in Auto mode on macOS in case an existing dev image predates x86_64 target.
        build_x86_64_fixtures_with_targets(root, &installed).ok()
    } else {
        None
    };
    Ok(FixtureDirs { arm64, x86_64 })
}

fn build_arm64_fixtures(root: &Path) -> Result<PathBuf, String> {
    let installed = installed_rust_targets();
    build_arm64_fixtures_with_targets(root, &installed)
}

fn build_arm64_fixtures_with_targets(root: &Path, installed: &[String]) -> Result<PathBuf, String> {
    let out_dir = root
        .join("target")
        .join("fixtures")
        .join("aarch64-linux-musl");

    let fixtures = [
        ("fixtures/spinloop.rs", "spinloop"),
        (
            "fixtures/spinloop_raw_sigaction.rs",
            "spinloop-raw-sigaction",
        ),
        ("fixtures/vdso_clock.rs", "vdso-clock"),
        ("fixtures/proc_model.rs", "proc-model"),
        ("fixtures/volume_io.rs", "volume-io"),
    ];

    if installed.iter().any(|t| t == MUSL_ARM64_TARGET) {
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
        for (src_rel, bin_name) in fixtures {
            compile_musl_fixture(root, MUSL_ARM64_TARGET, src_rel, &out_dir.join(bin_name))?;
        }
        fetch_busybox(
            root,
            &out_dir,
            "aarch64",
            BUSYBOX_APK_SHA256_AARCH64,
            EM_AARCH64,
        )?;
        return Ok(out_dir);
    }

    if cfg!(target_os = "macos") {
        ensure_dev_image(root, false)?;
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
        for (src_rel, bin_name) in fixtures {
            compile_musl_fixture_in_docker(
                root,
                MUSL_ARM64_TARGET,
                "aarch64-linux-musl",
                src_rel,
                bin_name,
            )?;
        }
        fetch_busybox(
            root,
            &out_dir,
            "aarch64",
            BUSYBOX_APK_SHA256_AARCH64,
            EM_AARCH64,
        )?;
        return Ok(out_dir);
    }

    Err(format!(
        "Rust target `{MUSL_ARM64_TARGET}` is not installed. Run `rustup target add {MUSL_ARM64_TARGET}`."
    ))
}

fn build_x86_64_fixtures(root: &Path) -> Result<PathBuf, String> {
    let installed = installed_rust_targets();
    build_x86_64_fixtures_with_targets(root, &installed)
}

fn build_x86_64_fixtures_with_targets(
    root: &Path,
    installed: &[String],
) -> Result<PathBuf, String> {
    let out_dir = root
        .join("target")
        .join("fixtures")
        .join("x86_64-linux-musl");

    let fixtures = [
        ("fixtures/spinloop.rs", "spinloop"),
        (
            "fixtures/spinloop_raw_sigaction.rs",
            "spinloop-raw-sigaction",
        ),
        ("fixtures/vdso_clock.rs", "vdso-clock"),
        ("fixtures/proc_model.rs", "proc-model"),
        ("fixtures/volume_io.rs", "volume-io"),
    ];

    if installed.iter().any(|t| t == MUSL_X86_64_TARGET) {
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
        for (src_rel, bin_name) in fixtures {
            compile_musl_fixture(root, MUSL_X86_64_TARGET, src_rel, &out_dir.join(bin_name))?;
        }
        fetch_busybox(
            root,
            &out_dir,
            "x86_64",
            BUSYBOX_APK_SHA256_X86_64,
            EM_X86_64,
        )?;
        return Ok(out_dir);
    }

    if cfg!(target_os = "macos") {
        ensure_dev_image(root, false)?;
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
        for (src_rel, bin_name) in fixtures {
            compile_musl_fixture_in_docker(
                root,
                MUSL_X86_64_TARGET,
                "x86_64-linux-musl",
                src_rel,
                bin_name,
            )
            .map_err(|e| {
                format!(
                    "{e} (if `{DEV_IMAGE_TAG}` predates x86_64-unknown-linux-musl, rebuild it with `docker build --platform linux/arm64 -t {DEV_IMAGE_TAG} -f {DEV_DOCKERFILE} .`)"
                )
            })?;
        }
        fetch_busybox(
            root,
            &out_dir,
            "x86_64",
            BUSYBOX_APK_SHA256_X86_64,
            EM_X86_64,
        )?;
        return Ok(out_dir);
    }

    Err(format!(
        "Rust target `{MUSL_X86_64_TARGET}` is not installed. Run `rustup target add {MUSL_X86_64_TARGET}`."
    ))
}

fn fixture_is_up_to_date(src: &Path, dst: &Path) -> bool {
    let Ok(dst_meta) = fs::metadata(dst) else {
        return false;
    };
    if !dst_meta.is_file() || dst_meta.len() == 0 {
        return false;
    }
    let Ok(dst_mtime) = dst_meta.modified() else {
        return false;
    };
    let Ok(src_mtime) = fs::metadata(src).and_then(|m| m.modified()) else {
        return false;
    };
    if dst_mtime < src_mtime {
        return false;
    }
    if let Ok(exe) = env::current_exe()
        && let Ok(exe_mtime) = fs::metadata(exe).and_then(|m| m.modified())
        && dst_mtime < exe_mtime
    {
        return false;
    }
    true
}

fn unique_tmp_path(dst: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    dst.with_file_name(format!(".{name}.tmp-{}-{n}", std::process::id()))
}

fn compile_musl_fixture_in_docker(
    root: &Path,
    target: &str,
    out_subdir: &str,
    src_rel: &str,
    bin_name: &str,
) -> Result<(), String> {
    let src = root.join(src_rel);
    let dst = root
        .join("target")
        .join("fixtures")
        .join(out_subdir)
        .join(bin_name);
    if fixture_is_up_to_date(&src, &dst) {
        return Ok(());
    }
    let tmp_host = unique_tmp_path(&dst);
    let tmp_name = tmp_host
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid temp fixture filename".to_owned())?;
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
        DEV_IMAGE_TAG,
        "rustc",
        "--edition=2024",
        "--target",
        target,
        "-C",
        "linker=rust-lld",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "relocation-model=static",
        "-O",
        "-o",
        &format!("/work/target/fixtures/{out_subdir}/{tmp_name}"),
        src_rel,
    ]);
    let res = run_checked(
        &mut docker,
        &format!("docker build fixture {target}/{bin_name}"),
    );
    if res.is_err() {
        let _ = fs::remove_file(&tmp_host);
        return res;
    }
    fs::rename(&tmp_host, &dst).map_err(|e| {
        let _ = fs::remove_file(&tmp_host);
        format!(
            "failed to atomically rename {} -> {}: {e}",
            tmp_host.display(),
            dst.display()
        )
    })
}

fn compile_musl_fixture(
    root: &Path,
    target: &str,
    src_rel: &str,
    dst: &Path,
) -> Result<(), String> {
    let src = root.join(src_rel);
    if fixture_is_up_to_date(&src, dst) {
        return Ok(());
    }
    let tmp = unique_tmp_path(dst);
    let mut cmd = Command::new("rustc");
    cmd.current_dir(root).args([
        "--edition=2024",
        "--target",
        target,
        "-C",
        "linker=rust-lld",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "relocation-model=static",
        "-O",
        "-o",
    ]);
    cmd.arg(&tmp).arg(&src);
    let label = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    let res = run_checked(&mut cmd, &format!("build fixture {target}/{label}"));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        return res;
    }
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "failed to atomically rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        )
    })
}

fn fetch_busybox(
    root: &Path,
    out_dir: &Path,
    arch: &str,
    sha256: &str,
    machine: u16,
) -> Result<(), String> {
    let cache_dir = root.join("target").join("fixtures").join("downloads");
    let name = format!("{arch}-{BUSYBOX_APK}");
    let apk = cache_dir.join(&name);
    download_pinned_from(
        &[
            &format!("{BUSYBOX_RELEASE_URL}/{name}"),
            &format!("{BUSYBOX_APK_URL}/{arch}/{BUSYBOX_APK}"),
        ],
        sha256,
        &apk,
    )?;

    let dst = out_dir.join("busybox");
    if fixture_is_up_to_date(&apk, &dst) {
        return Ok(());
    }
    let tmp_dir = unique_tmp_path(&dst);
    let res = extract_busybox(&apk, &tmp_dir, machine).and_then(|bin| {
        fs::rename(&bin, &dst).map_err(|e| format!("failed to rename to {}: {e}", dst.display()))
    });
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

/// Downloads the first of `urls` that yields the pinned digest. An attempt is cut off at one
/// minute and a source gets at most two, so a source that hangs leaves the next one time within
/// the fixtures step.
fn download_pinned_from(urls: &[&str], sha256: &str, dst: &Path) -> Result<(), String> {
    const LIMITS: [&str; 8] = [
        "--connect-timeout",
        "15",
        "--max-time",
        "60",
        "--retry",
        "1",
        "--retry-max-time",
        "60",
    ];
    let mut errors = Vec::new();
    for url in urls {
        match download_pinned_within(url, sha256, dst, &LIMITS) {
            Ok(()) => return Ok(()),
            Err(e) => errors.push(e),
        }
    }
    Err(errors.join("; then "))
}

/// Downloads `url` to `dst` unless `dst` already has the pinned digest.
fn download_pinned(url: &str, sha256: &str, dst: &Path) -> Result<(), String> {
    download_pinned_within(url, sha256, dst, &["--retry", "3", "--max-time", "300"])
}

/// A `dst` with the pinned digest is used as it is, without writing beside it. One with any other
/// digest is removed first, so a failed download leaves nothing there; that check, the removal
/// and the rename run under `dst`'s lock, so one run cannot remove what another has just verified.
fn download_pinned_within(
    url: &str,
    sha256: &str,
    dst: &Path,
    limits: &[&str],
) -> Result<(), String> {
    // Only a hit counts here: a file that another run removes under this read is settled below.
    if matches!(has_digest(dst, sha256), Ok(true)) {
        return Ok(());
    }
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }
    let _lock = lock_download(dst)?;
    fetch_pinned_locked(url, sha256, dst, limits)
}

fn has_digest(path: &Path, sha256: &str) -> Result<bool, String> {
    Ok(path.is_file() && sha256_file(path)? == sha256)
}

fn fetch_pinned_locked(url: &str, sha256: &str, dst: &Path, limits: &[&str]) -> Result<(), String> {
    if has_digest(dst, sha256)? {
        return Ok(());
    }
    if dst.is_file() {
        fs::remove_file(dst).map_err(|e| format!("failed to remove {}: {e}", dst.display()))?;
    }
    let tmp = unique_tmp_path(dst);
    let mut curl = Command::new("curl");
    curl.arg("-fsSL").args(limits).arg("-o").arg(&tmp).arg(url);
    let res = run_checked(&mut curl, &format!("download {url}")).and_then(|()| {
        let got = sha256_file(&tmp)?;
        if got != sha256 {
            return Err(format!(
                "sha256 mismatch for {url}: expected {sha256}, got {got}"
            ));
        }
        fs::rename(&tmp, dst).map_err(|e| format!("failed to rename to {}: {e}", dst.display()))
    });
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn download_lock_path(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    dst.with_file_name(format!(".{name}.lock"))
}

fn lock_download(dst: &Path) -> Result<File, String> {
    let path = download_lock_path(dst);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("failed to lock {}: {e}", path.display()))?;
    Ok(file)
}

fn ubuntu_base(arch: &str) -> (&'static str, &'static str) {
    match arch {
        "aarch64" => ("arm64", UBUNTU_BASE_SHA256_ARM64),
        _ => ("amd64", UBUNTU_BASE_SHA256_AMD64),
    }
}

fn ubuntu_rootfs_is_current(out_dir: &Path, sha256: &str) -> bool {
    out_dir.join("ubuntu-rootfs").is_dir()
        && fs::read_to_string(out_dir.join("ubuntu-rootfs.sha256"))
            .is_ok_and(|s| s.trim() == sha256)
}

/// `target/fixtures/<arch>-linux-gnu/`, once `fixtures --ubuntu` has installed the pinned release there.
fn ubuntu_fixture_dir(root: &Path, arch: &str) -> Option<PathBuf> {
    let dir = root
        .join("target")
        .join("fixtures")
        .join(format!("{arch}-linux-gnu"));
    ubuntu_rootfs_is_current(&dir, ubuntu_base(arch).1).then_some(dir)
}

/// Installs the pinned `ubuntu-base.tar.gz` in `target/fixtures/<arch>-linux-gnu/` and, beside it,
/// the tree unpacked as the calling user (`ubuntu-rootfs/`), the list of what that unpack leaves out
/// (`ubuntu-rootfs.dropped`) and the digest of the tarball the tree came from (`ubuntu-rootfs.sha256`).
fn fetch_ubuntu(root: &Path, arch: &str) -> Result<PathBuf, String> {
    let (deb_arch, sha256) = ubuntu_base(arch);
    let out_dir = root
        .join("target")
        .join("fixtures")
        .join(format!("{arch}-linux-gnu"));
    let tarball = out_dir.join("ubuntu-base.tar.gz");
    let url = format!("{UBUNTU_BASE_URL}/ubuntu-base-24.04.5-base-{deb_arch}.tar.gz");
    download_pinned(&url, sha256, &tarball)?;

    let rootfs = out_dir.join("ubuntu-rootfs");
    let stamp = out_dir.join("ubuntu-rootfs.sha256");
    if ubuntu_rootfs_is_current(&out_dir, sha256) {
        return Ok(out_dir);
    }
    let tmp = unique_tmp_path(&rootfs);
    let res = unpack_tar_gz(&tarball, &tmp).and_then(|dropped| {
        if ubuntu_rootfs_is_current(&out_dir, sha256) {
            return fs::remove_dir_all(&tmp)
                .map_err(|e| format!("failed to remove {}: {e}", tmp.display()));
        }
        let install = || {
            let _ = fs::remove_file(&stamp);
            if rootfs.exists() {
                fs::remove_dir_all(&rootfs)?;
            }
            fs::rename(&tmp, &rootfs)?;
            fs::write(
                out_dir.join("ubuntu-rootfs.dropped"),
                dropped.join("\n") + "\n",
            )?;
            fs::write(&stamp, format!("{sha256}\n"))
        };
        install()
            .map_err(|e: std::io::Error| format!("failed to install {}: {e}", rootfs.display()))
    });
    if res.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    res.map(|()| out_dir)
}

fn unpack_tar_gz(tarball: &Path, dest: &Path) -> Result<Vec<String>, String> {
    let mut gzip = Command::new("gzip")
        .arg("-dc")
        .arg(tarball)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn gzip: {e}"))?;
    let stdout = gzip.stdout.take().expect("stdout was piped");
    let res = untar::unpack(BufReader::new(stdout), dest);
    let status = gzip
        .wait()
        .map_err(|e| format!("failed while waiting for gzip: {e}"))?;
    let dropped = res?;
    if !status.success() {
        return Err(format!("gzip -dc {} failed ({status})", tarball.display()));
    }
    Ok(dropped)
}

fn extract_busybox(apk: &Path, tmp_dir: &Path, machine: u16) -> Result<PathBuf, String> {
    fs::create_dir_all(tmp_dir)
        .map_err(|e| format!("failed to create {}: {e}", tmp_dir.display()))?;
    let out = Command::new("tar")
        .arg("-xmzf")
        .arg(apk)
        .arg("-C")
        .arg(tmp_dir)
        .arg("bin/busybox.static")
        .output()
        .map_err(|e| format!("failed to spawn tar: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "failed to extract {}: {}",
            apk.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let bin = tmp_dir.join("bin").join("busybox.static");
    let bytes = fs::read(&bin).map_err(|e| format!("failed to read {}: {e}", bin.display()))?;
    check_static_elf(&bytes, machine)
        .map_err(|e| format!("{} is not a static ELF64 executable: {e}", bin.display()))?;
    Ok(bin)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .or_else(|_| {
            Command::new("shasum")
                .args(["-a", "256"])
                .arg(path)
                .output()
        })
        .map_err(|e| format!("failed to spawn sha256sum or shasum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(hex) if out.status.success() => Ok(hex.to_owned()),
        _ => Err(format!("failed to hash {}", path.display())),
    }
}

fn sha256_bytes(bytes: &[u8]) -> Result<String, String> {
    let run = |prog: &str, args: &[&str]| -> std::io::Result<std::process::Output> {
        let mut child = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let write_res = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(bytes)
        } else {
            Ok(())
        };
        // Reap the child on every path, including when writing to stdin fails.
        let output_res = child.wait_with_output();
        write_res?;
        output_res
    };
    let out = run("sha256sum", &[])
        .or_else(|_| run("shasum", &["-a", "256"]))
        .map_err(|e| format!("failed to spawn sha256sum or shasum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(hex) if out.status.success() => Ok(hex.to_owned()),
        _ => Err("failed to hash input bytes".to_owned()),
    }
}

/// Requires a little-endian ELF64 of `machine` with no `PT_INTERP` and no `PT_DYNAMIC`.
fn check_static_elf(b: &[u8], machine: u16) -> Result<(), String> {
    let le = |off: u64, len: usize| -> Option<u64> {
        let s = b.get(usize::try_from(off).ok()?..)?.get(..len)?;
        Some(s.iter().rev().fold(0, |acc, &x| acc << 8 | u64::from(x)))
    };
    if b.get(..6) != Some(b"\x7fELF\x02\x01") {
        return Err("not a little-endian ELF64".into());
    }
    if le(18, 2) != Some(u64::from(machine)) {
        return Err(format!("e_machine {:?}, expected {machine}", le(18, 2)));
    }
    let (Some(phoff), Some(phentsize), Some(phnum)) = (le(32, 8), le(54, 2), le(56, 2)) else {
        return Err("truncated header".into());
    };
    for i in 0..phnum {
        match phoff.checked_add(i * phentsize).and_then(|off| le(off, 4)) {
            None => return Err("truncated program headers".into()),
            Some(2) => return Err("has PT_DYNAMIC".into()),
            Some(3) => return Err("has PT_INTERP".into()),
            Some(_) => {}
        }
    }
    Ok(())
}

fn installed_rust_targets() -> Vec<String> {
    let Ok(output) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

fn ensure_dev_image(root: &Path, force_rebuild: bool) -> Result<(), String> {
    if !force_rebuild {
        let inspect = Command::new("docker")
            .args(["image", "inspect", DEV_IMAGE_TAG])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("failed to run docker: {e}"))?;
        if inspect.success() {
            return Ok(());
        }
    }

    println!("==> Building arm64 Linux dev container image `{DEV_IMAGE_TAG}`");
    let mut build = Command::new("docker");
    build.current_dir(root).args([
        "build",
        "--platform",
        "linux/arm64",
        "-t",
        DEV_IMAGE_TAG,
        "-f",
        DEV_DOCKERFILE,
        ".",
    ]);
    run_checked(&mut build, "docker build dev container")
}

/// Verify repository policies:
/// - Rule 1 & Rule H1: strict kernel tier DAG (`abi..sys`) and no dep on `rvisor-kernel-platform`
/// - Rule 4: `#![forbid(unsafe_code)]` across every crate root outside the allowlist
/// - Rule 5: dependencies in crate manifests reference `[workspace.dependencies]` via `workspace = true`
/// - Toolchain consistency: `docker/dev.Dockerfile` and `docker/gpu-checkpoint.Dockerfile` match
///   `rust-toolchain.toml` when present
fn verify_repo_policies(root: &Path) -> Result<(), String> {
    let crates_dir = root.join("crates");
    let mut entries: Vec<PathBuf> = fs::read_dir(&crates_dir)
        .map_err(|e| format!("failed to read {}: {e}", crates_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    entries.sort();

    for crate_dir in entries {
        let Some(name) = crate_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };

        // Rule 4: check `#![forbid(unsafe_code)]` in every crate root outside allowlist.
        if !UNSAFE_ALLOWLIST.contains(&name) {
            for path in collect_crate_roots(&crate_dir)? {
                let text = fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                if !has_forbid_unsafe_attr(&text) {
                    return Err(format!(
                        "repo rule 4 violation: {} must contain `#![forbid(unsafe_code)]`",
                        path.display()
                    ));
                }
            }
        }

        let cargo_toml = crate_dir.join("Cargo.toml");
        if cargo_toml.is_file() {
            let text = fs::read_to_string(&cargo_toml)
                .map_err(|e| format!("failed to read {}: {e}", cargo_toml.display()))?;

            // Rule 5: crate dependencies must be declared via `[workspace.dependencies]`.
            check_workspace_deps_toml(&cargo_toml, &text)?;

            // Rule 1 & Rule H1: kernel crates abi..sys must follow strict top-down DAG order
            // and must never depend on rvisor-kernel-platform.
            if let Some(pos) = KERNEL_H1_CRATES.iter().position(|&k| k == name) {
                check_kernel_dag_toml(&cargo_toml, pos, &text)?;
            }
        }
    }

    verify_toolchain_alignment(root)?;
    verify_binary_version_alignment(root)?;

    Ok(())
}

/// Collect every Rust crate root file inside `crate_dir`:
/// `src/lib.rs`, `src/main.rs`, `build.rs`, top-level `*.rs` files under
/// `src/bin/`, `tests/`, `benches/`, and `examples/`, and Cargo's multi-file
/// crate roots `<subdir>/<name>/main.rs` (excluding helper modules like `tests/common/mod.rs`).
fn collect_crate_roots(crate_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut roots = Vec::new();
    for rel in ["src/lib.rs", "src/main.rs", "build.rs"] {
        let path = crate_dir.join(rel);
        if path.is_file() {
            roots.push(path);
        }
    }
    for subdir in ["src/bin", "tests", "benches", "examples"] {
        let dir = crate_dir.join(subdir);
        if !dir.is_dir() {
            continue;
        }
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .map_err(|e| format!("failed to read {}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter_map(|p| {
                if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("rs") {
                    Some(p)
                } else if p.is_dir() {
                    let main_rs = p.join("main.rs");
                    main_rs.is_file().then_some(main_rs)
                } else {
                    None
                }
            })
            .collect();
        files.sort();
        roots.extend(files);
    }
    Ok(roots)
}

fn verify_toolchain_alignment(root: &Path) -> Result<(), String> {
    let toolchain_toml = root.join("rust-toolchain.toml");
    if !toolchain_toml.is_file() {
        return Ok(());
    }
    let tc_text = fs::read_to_string(&toolchain_toml)
        .map_err(|e| format!("failed to read {}: {e}", toolchain_toml.display()))?;

    let dev_dockerfile = root.join(DEV_DOCKERFILE);
    if dev_dockerfile.is_file() {
        let df_text = fs::read_to_string(&dev_dockerfile)
            .map_err(|e| format!("failed to read {}: {e}", dev_dockerfile.display()))?;
        check_toolchain_dockerfile_match(&tc_text, &df_text)?;
    }

    let gpu_dockerfile = root.join(gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE);
    if gpu_dockerfile.is_file() {
        let df_text = fs::read_to_string(&gpu_dockerfile)
            .map_err(|e| format!("failed to read {}: {e}", gpu_dockerfile.display()))?;
        check_toolchain_arg_dockerfile_match(
            &tc_text,
            &df_text,
            gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE,
        )?;
    }

    Ok(())
}

fn parse_toolchain_channel(toolchain_toml: &str) -> Result<String, String> {
    let channel = toolchain_toml.lines().find_map(|raw| {
        let line = strip_toml_comment(raw).trim();
        let (k, v) = line.split_once('=')?;
        let val = unquote_toml_str(v);
        (k.trim() == "channel" && !val.is_empty()).then(|| val.to_owned())
    });
    channel.ok_or_else(|| "rust-toolchain.toml is missing non-empty `channel = \"...\"`".into())
}

fn check_toolchain_dockerfile_match(toolchain_toml: &str, dockerfile: &str) -> Result<(), String> {
    let channel = parse_toolchain_channel(toolchain_toml)?;
    let expected_prefix = format!("rust:{channel}-");
    let exact_match = format!("rust:{channel}");
    let matched = dockerfile.lines().any(|raw| {
        let mut tokens = raw.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        if !first.eq_ignore_ascii_case("FROM") {
            return false;
        }
        let Some(image) = tokens.find(|tok| !tok.starts_with("--")) else {
            return false;
        };
        image.starts_with(&expected_prefix) || image == exact_match
    });
    if !matched {
        return Err(format!(
            "toolchain drift: {DEV_DOCKERFILE} `FROM rust:...` does not match rust-toolchain.toml channel `{channel}`"
        ));
    }
    Ok(())
}

fn check_toolchain_arg_dockerfile_match(
    toolchain_toml: &str,
    dockerfile: &str,
    dockerfile_path: &str,
) -> Result<(), String> {
    let channel = parse_toolchain_channel(toolchain_toml)?;
    let matched = dockerfile.lines().any(|raw| {
        let mut tokens = raw.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        if !first.eq_ignore_ascii_case("ARG") {
            return false;
        }
        let Some(binding) = tokens.next() else {
            return false;
        };
        let Some(val) = binding.strip_prefix("RUST_TOOLCHAIN=") else {
            return false;
        };
        unquote_toml_str(val) == channel
    });
    if !matched {
        return Err(format!(
            "toolchain drift: {dockerfile_path} `ARG RUST_TOOLCHAIN=...` does not match rust-toolchain.toml channel `{channel}`"
        ));
    }
    Ok(())
}

fn verify_binary_version_alignment(root: &Path) -> Result<(), String> {
    let protocol_lib = root.join("crates/rvisor-protocol/src/lib.rs");
    let text = fs::read_to_string(&protocol_lib)
        .map_err(|e| format!("failed to read {}: {e}", protocol_lib.display()))?;
    check_binary_version_tag_match(&text, BINARY_VERSION_TAG)
}

fn check_binary_version_tag_match(protocol_lib_rs: &str, xtask_tag: &str) -> Result<(), String> {
    let protocol_tag = protocol_lib_rs.lines().find_map(|raw| {
        let line = raw.trim();
        let rhs = line.strip_prefix("pub const BINARY_VERSION_TAG: &str =")?;
        let val = rhs.trim().trim_end_matches(';').trim();
        let unquoted = val.strip_prefix('"')?.strip_suffix('"')?;
        (!unquoted.is_empty()).then_some(unquoted)
    });
    let Some(protocol_tag) = protocol_tag else {
        return Err(
            "crates/rvisor-protocol/src/lib.rs is missing `pub const BINARY_VERSION_TAG: &str = \"...\";`"
                .into(),
        );
    };
    if protocol_tag != xtask_tag {
        return Err(format!(
            "binary version drift: xtask BINARY_VERSION_TAG (`{xtask_tag}`) does not match rvisor-protocol (`{protocol_tag}`)"
        ));
    }
    Ok(())
}

/// Rule 5: ensure every dependency in a workspace crate's `Cargo.toml` references
/// `[workspace.dependencies]` (`workspace = true`) rather than specifying an inline
/// `version`, `git`, or `path`.
fn check_workspace_deps_toml(cargo_toml: &Path, text: &str) -> Result<(), String> {
    let mut section = DepSection::None;
    let mut bracket_depth: i32 = 0;
    let mut pending_inline: Option<(String, String)> = None;

    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        if let Some((dep_key, mut acc)) = pending_inline.take() {
            acc.push(' ');
            acc.push_str(line);
            update_bracket_depth(line, &mut bracket_depth);
            if bracket_depth == 0 {
                if !inline_table_has_workspace_true(&acc) {
                    return Err(format!(
                        "repo rule 5 violation: {} declares `{dep_key}` without `workspace = true`",
                        cargo_toml.display()
                    ));
                }
            } else {
                pending_inline = Some((dep_key, acc));
            }
            continue;
        }

        if bracket_depth == 0 && line.starts_with('[') && line.ends_with(']') {
            if line.starts_with("[[") {
                section = DepSection::None;
                continue;
            }
            let header = &line[1..line.len() - 1];
            section = classify_any_dep_header(header);
            continue;
        }

        if section != DepSection::None
            && bracket_depth == 0
            && let Some((lhs, rhs)) = line.split_once('=')
        {
            let key_parts = split_toml_path(lhs);
            let rhs_trim = rhs.trim();
            match section {
                DepSection::DepTable => {
                    if let Some(dep_key) = key_parts.first() {
                        // Direct string version: `foo = "1.0"` or `foo.version = "1.0"`
                        if rhs_trim.starts_with('"') || rhs_trim.starts_with('\'') {
                            if key_parts.len() == 1
                                || matches!(
                                    key_parts.get(1).map(String::as_str),
                                    Some("version" | "git" | "path")
                                )
                            {
                                return Err(format!(
                                    "repo rule 5 violation: {} declares `{dep_key}` inline instead of `{{ workspace = true }}`",
                                    cargo_toml.display()
                                ));
                            }
                        } else if rhs_trim.starts_with('{') {
                            update_bracket_depth(line, &mut bracket_depth);
                            if bracket_depth == 0 {
                                if !inline_table_has_workspace_true(rhs_trim) {
                                    return Err(format!(
                                        "repo rule 5 violation: {} declares `{dep_key}` without `workspace = true`",
                                        cargo_toml.display()
                                    ));
                                }
                            } else {
                                pending_inline = Some((dep_key.clone(), rhs_trim.to_owned()));
                            }
                            continue;
                        }
                    }
                }
                DepSection::DepSubtable => {
                    if matches!(
                        key_parts.as_slice(),
                        [k] if matches!(k.as_str(), "version" | "git" | "path")
                    ) {
                        return Err(format!(
                            "repo rule 5 violation: {} declares `{}` in a dependency subtable instead of `workspace = true`",
                            cargo_toml.display(),
                            key_parts[0]
                        ));
                    }
                }
                DepSection::None => {}
            }
        }

        update_bracket_depth(line, &mut bracket_depth);
    }

    if let Some((dep_key, acc)) = pending_inline
        && !inline_table_has_workspace_true(&acc)
    {
        return Err(format!(
            "repo rule 5 violation: {} declares `{dep_key}` without `workspace = true`",
            cargo_toml.display()
        ));
    }

    Ok(())
}

/// Split top-level comma-separated entries inside a `{ ... }` inline table while
/// respecting single/double quotes and nested `[...]` / `{...}` delimiters.
fn split_top_level_inline_entries(inner: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut depth = 0usize;

    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                entries.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= inner.len() {
        entries.push(&inner[start..]);
    }
    entries
}

fn classify_any_dep_header(header: &str) -> DepSection {
    let segments = split_toml_path(header);
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    match slices.as_slice() {
        ["dependencies"]
        | ["dev-dependencies"]
        | ["build-dependencies"]
        | ["target", _, "dependencies"]
        | ["target", _, "dev-dependencies"]
        | ["target", _, "build-dependencies"] => DepSection::DepTable,
        ["dependencies", _]
        | ["dev-dependencies", _]
        | ["build-dependencies", _]
        | ["target", _, "dependencies", _]
        | ["target", _, "dev-dependencies", _]
        | ["target", _, "build-dependencies", _] => DepSection::DepSubtable,
        _ => DepSection::None,
    }
}

fn inline_table_has_workspace_true(rhs: &str) -> bool {
    let Some(start) = rhs.find('{') else {
        return false;
    };
    let Some(end) = rhs.rfind('}') else {
        return false;
    };
    if end <= start {
        return false;
    }
    for entry in split_top_level_inline_entries(&rhs[start + 1..end]) {
        if let Some((k, v)) = entry.split_once('=')
            && unquote_toml_str(k) == "workspace"
            && v.trim() == "true"
        {
            return true;
        }
    }
    false
}

fn update_bracket_depth(line: &str, bracket_depth: &mut i32) {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '[' | '{' => *bracket_depth += 1,
            ']' | '}' => *bracket_depth = (*bracket_depth - 1).max(0),
            _ => {}
        }
    }
}

fn check_kernel_dag_toml(cargo_toml: &Path, pos: usize, text: &str) -> Result<(), String> {
    if depends_on_crate(text, "rvisor-kernel-platform") {
        return Err(format!(
            "Rule H1 violation: {} must not depend on `rvisor-kernel-platform`",
            cargo_toml.display()
        ));
    }
    for &later in &KERNEL_H1_CRATES[pos..] {
        if depends_on_crate(text, later) {
            return Err(format!(
                "Rule 1 kernel DAG violation: {} (`{}`) must not depend on lower/same-tier crate `{later}`",
                cargo_toml.display(),
                KERNEL_H1_CRATES[pos]
            ));
        }
    }
    Ok(())
}

/// Skip a nested Rust block comment (`/* ... */`) starting at `bytes[*i] == b'/' && bytes[*i + 1] == b'*'`.
/// Returns `false` if the block comment is unclosed before EOF.
fn skip_rust_block_comment(bytes: &[u8], i: &mut usize) -> bool {
    let mut depth = 1usize;
    *i += 2;
    while *i + 1 < bytes.len() && depth > 0 {
        if bytes[*i..].starts_with(b"/*") {
            depth += 1;
            *i += 2;
        } else if bytes[*i..].starts_with(b"*/") {
            depth -= 1;
            *i += 2;
        } else {
            *i += 1;
        }
    }
    depth == 0
}

/// Skip a Rust normal string (`"..."`) starting at `bytes[*i] == b'"'`.
fn skip_rust_string(bytes: &[u8], i: &mut usize) -> bool {
    *i += 1;
    while *i < bytes.len() {
        if bytes[*i] == b'\\' {
            *i += 2;
            continue;
        }
        if bytes[*i] == b'"' {
            *i += 1;
            return true;
        }
        *i += 1;
    }
    false
}

/// Try to skip a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) at `*i`.
/// Returns `Some(true)` if consumed cleanly, `Some(false)` if unclosed, or `None` if not a raw string.
fn try_skip_rust_raw_string(bytes: &[u8], i: &mut usize) -> Option<bool> {
    let mut j = *i;
    if bytes[j] == b'b' || bytes[j] == b'c' {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'r' {
        return None;
    }
    j += 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"' {
            let mut k = j + 1;
            let mut matched = 0usize;
            while k < bytes.len() && matched < hashes && bytes[k] == b'#' {
                matched += 1;
                k += 1;
            }
            if matched == hashes {
                *i = k;
                return Some(true);
            }
        }
        j += 1;
    }
    *i = bytes.len();
    Some(false)
}

/// Scan crate-level inner attributes at the top of a Rust source file (skipping
/// arbitrarily long license/doc headers, nested block comments, and literals inside
/// attributes) for `#![forbid(unsafe_code)]` (or `#![forbid(..., unsafe_code, ...)]`).
fn has_forbid_unsafe_attr(source: &str) -> bool {
    let bytes = source.as_bytes();
    let mut i = 0;

    // Skip UTF-8 BOM if present.
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        i = 3;
    }

    while i < bytes.len() {
        // Skip whitespace.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        // Skip line comments (`//`, `//!`, `///`).
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip nested block comments (`/* ... */`, `/*! ... */`).
        if bytes[i..].starts_with(b"/*") {
            if !skip_rust_block_comment(bytes, &mut i) {
                return false;
            }
            continue;
        }
        // Parse an inner crate attribute `#![ ... ]` while respecting strings, chars, and comments.
        if bytes[i..].starts_with(b"#![") {
            let start = i;
            i += 2; // point at '['
            let mut depth = 0usize;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"//") {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                if bytes[i..].starts_with(b"/*") {
                    if !skip_rust_block_comment(bytes, &mut i) {
                        return false;
                    }
                    continue;
                }
                if let Some(ok) = try_skip_rust_raw_string(bytes, &mut i) {
                    if !ok {
                        return false;
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    if !skip_rust_string(bytes, &mut i) {
                        return false;
                    }
                    continue;
                }
                if bytes[i] == b'\'' {
                    // Character literal (`'x'`, `'\''`, `'\u{...}'`) vs lifetime (`'a`).
                    if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                        // Escaped char literal ends at the next `'`.
                        let mut k = i + 3;
                        while k < bytes.len() && bytes[k] != b'\'' && bytes[k] != b'\n' {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'\'' {
                            i = k + 1;
                            continue;
                        }
                    } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                        i += 3;
                        continue;
                    }
                }
                if bytes[i] == b'[' {
                    depth += 1;
                } else if bytes[i] == b']' {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                i += 1;
            }
            if depth != 0 {
                return false;
            }
            if attr_forbids_unsafe_code(&source[start..i]) {
                return true;
            }
            continue;
        }
        // First non-comment, non-inner-attribute token: crate-level attributes are done.
        break;
    }
    false
}

fn attr_forbids_unsafe_code(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(inner) = compact
        .strip_prefix("#![forbid(")
        .and_then(|s| s.strip_suffix(")]"))
    else {
        return false;
    };
    inner.split(',').any(|lint| lint == "unsafe_code")
}

/// Strip an inline TOML `#` comment outside single or double quotes.
fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Split a TOML dotted key/header path into segments while respecting quotes.
fn split_toml_path(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '.' => {
                let seg = current.trim().to_owned();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let seg = current.trim().to_owned();
    if !seg.is_empty() {
        parts.push(seg);
    }
    parts
}

fn unquote_toml_str(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DepSection {
    None,
    /// `[dependencies]`, `[build-dependencies]`, or `[target.<cfg>.(build-)?dependencies]`.
    DepTable,
    /// `[dependencies.<alias>]`, `[build-dependencies.<alias>]`, or `[target.<cfg>.(build-)?dependencies.<alias>]`.
    DepSubtable,
}

fn classify_toml_header(header: &str) -> (DepSection, Option<String>) {
    let segments = split_toml_path(header);
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    match slices.as_slice() {
        ["dependencies"] | ["build-dependencies"] => (DepSection::DepTable, None),
        ["dependencies", alias] | ["build-dependencies", alias] => {
            (DepSection::DepSubtable, Some((*alias).to_owned()))
        }
        ["target", _, "dependencies"] | ["target", _, "build-dependencies"] => {
            (DepSection::DepTable, None)
        }
        ["target", _, "dependencies", alias] | ["target", _, "build-dependencies", alias] => {
            (DepSection::DepSubtable, Some((*alias).to_owned()))
        }
        _ => (DepSection::None, None),
    }
}

fn inline_table_package_equals(rhs: &str, dep_name: &str) -> bool {
    let Some(start) = rhs.find('{') else {
        return false;
    };
    let Some(end) = rhs.rfind('}') else {
        return false;
    };
    if end <= start {
        return false;
    }
    for entry in rhs[start + 1..end].split(',') {
        if let Some((k, v)) = entry.split_once('=')
            && unquote_toml_str(k) == "package"
            && unquote_toml_str(v) == dep_name
        {
            return true;
        }
    }
    false
}

fn depends_on_crate(cargo_toml: &str, dep_name: &str) -> bool {
    let mut section = DepSection::None;
    let mut bracket_depth: i32 = 0;

    for raw in cargo_toml.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        // Only treat `[...]` as a table header when not inside a multi-line value.
        if bracket_depth == 0 && line.starts_with('[') && line.ends_with(']') {
            if line.starts_with("[[") {
                section = DepSection::None;
                continue;
            }
            let header = &line[1..line.len() - 1];
            let (new_section, subtable_alias) = classify_toml_header(header);
            if subtable_alias.as_deref() == Some(dep_name) {
                return true;
            }
            section = new_section;
            continue;
        }

        if section != DepSection::None
            && let Some((lhs, rhs)) = line.split_once('=')
        {
            let key_parts = split_toml_path(lhs);
            match section {
                DepSection::DepTable => {
                    if key_parts.first().map(String::as_str) == Some(dep_name) {
                        return true;
                    }
                    if key_parts.len() == 2
                        && key_parts[1] == "package"
                        && unquote_toml_str(rhs) == dep_name
                    {
                        return true;
                    }
                    if inline_table_package_equals(rhs, dep_name) {
                        return true;
                    }
                }
                DepSection::DepSubtable => {
                    if key_parts.as_slice() == ["package"] && unquote_toml_str(rhs) == dep_name {
                        return true;
                    }
                }
                DepSection::None => {}
            }
        }

        update_bracket_depth(line, &mut bracket_depth);
    }
    false
}

/// Detect whether a failed command or its stderr output indicates an OOM kill
/// (Linux OOM killer sending `SIGKILL` -> container exit 137 or rustc `signal: 9`).
fn looks_like_oom(status: ExitStatus, stderr_tail: &str) -> bool {
    if status.code() == Some(137) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal() == Some(9) {
            return true;
        }
    }
    stderr_tail_indicates_oom(stderr_tail)
}

fn stderr_tail_indicates_oom(stderr_tail: &str) -> bool {
    const MARKERS: &[&str] = &[
        "signal: 9, SIGKILL",
        "signal: 9 (SIGKILL)",
        "SIGKILL: kill",
        "exit status: 137",
        "Cannot allocate memory",
        "memory allocation of",
        "Killed\n",
    ];
    if MARKERS.iter().any(|m| stderr_tail.contains(m)) {
        return true;
    }
    stderr_tail
        .lines()
        .any(|line| line.trim() == "Killed" || line.contains("out of memory"))
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<(), String> {
    cmd.stdout(Stdio::inherit()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{label}`: {e}"))?;

    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_bg = Arc::clone(&captured);

    let reader_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stderr_pipe);
        let mut line = String::new();
        let mut stderr_out = std::io::stderr();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let _ = stderr_out.write_all(line.as_bytes());
                    let _ = stderr_out.flush();
                    let mut buf = captured_bg.lock().unwrap();
                    // Keep up to 32 KiB of recent stderr for OOM diagnostics.
                    if buf.len() > 32 * 1024 {
                        let drain_to = buf.len() - 16 * 1024;
                        let cut = buf.ceil_char_boundary(drain_to);
                        buf.drain(..cut);
                    }
                    buf.push_str(&line);
                }
                Err(_) => break,
            }
        }
    });

    let status = child
        .wait()
        .map_err(|e| format!("failed while waiting for `{label}`: {e}"))?;
    let _ = reader_handle.join();

    if status.success() {
        return Ok(());
    }

    let stderr_text = captured.lock().unwrap().clone();
    if looks_like_oom(status, &stderr_text) {
        eprintln!(
            "\n========================================================================\n\
             ERROR: `{label}` was killed for lack of memory (SIGKILL / OOM, {status}).\n\
             A compiler or test process ran out of memory — do not mistake this for a\n\
             logic bug in the code. On macOS, Docker Desktop's Linux VM defaults to\n\
             ~7.7 GiB RAM; check concurrent builds or raise the VM memory limit.\n\
             ========================================================================\n"
        );
        return Err(format!(
            "`{label}` killed for lack of memory (SIGKILL / OOM, {status})"
        ));
    }

    Err(format!("`{label}` failed ({status})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oom_detection_catches_rustc_sigkill_and_killed_lines() {
        assert!(stderr_tail_indicates_oom(
            "error: could not compile `foo`\nCaused by: process didn't exit successfully: `rustc ...` (signal: 9, SIGKILL: kill)"
        ));
        assert!(stderr_tail_indicates_oom("Killed\n"));
        assert!(stderr_tail_indicates_oom(
            "fatal runtime error: Cannot allocate memory"
        ));
        assert!(!stderr_tail_indicates_oom(
            "error[E0425]: cannot find value `x`"
        ));
    }

    #[test]
    fn repo_policy_helpers_work() {
        assert!(has_forbid_unsafe_attr(
            "#![forbid(unsafe_code)]\n\nfn main() {}"
        ));
        assert!(!has_forbid_unsafe_attr("fn main() {}"));
        let toml = "[dependencies]\nrvisor-kernel-core = { workspace = true }\nrvisor-kernel-platform = { workspace = true }\n";
        assert!(depends_on_crate(toml, "rvisor-kernel-platform"));
        assert!(!depends_on_crate(toml, "rvisor-kernel-table"));
        assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, toml).is_err());

        // Strict kernel DAG: table (index 3) may depend on core (index 2) but not mm (index 6).
        let ok_toml = "[dependencies]\nrvisor-kernel-core = { workspace = true }\n";
        assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, ok_toml).is_ok());
        let bad_dag = "[dependencies]\nrvisor-kernel-mm = { workspace = true }\n";
        assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, bad_dag).is_err());
        // dev-dependencies are exempt from runtime DAG checks.
        let dev_dep_toml = "[dev-dependencies]\nrvisor-kernel-platform = { workspace = true }\n[target.'cfg(unix)'.dev-dependencies]\nrvisor-kernel-mm = { workspace = true }\n";
        assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, dev_dep_toml).is_ok());

        // Dotted keys, inline comments, target build-dependencies, subtables, renamed packages,
        // multi-line arrays, and metadata non-match edge cases.
        let dotted = "[dependencies] # runtime\nrvisor-kernel-mm.workspace = true\n";
        assert!(depends_on_crate(dotted, "rvisor-kernel-mm"));

        let target_build = "[target.'cfg(target_os = \"linux\")'.build-dependencies] # linux\n\"rvisor-kernel-mm\" = { workspace = true }\n";
        assert!(depends_on_crate(target_build, "rvisor-kernel-mm"));

        let subtable = "[dependencies.rvisor-kernel-platform]\nworkspace = true\n";
        assert!(depends_on_crate(subtable, "rvisor-kernel-platform"));

        let renamed_inline =
            "[dependencies]\nplat = { package = \"rvisor-kernel-platform\", workspace = true }\n";
        assert!(depends_on_crate(renamed_inline, "rvisor-kernel-platform"));

        let renamed_subtable =
            "[target.'cfg(unix)'.dependencies.plat]\npackage = \"rvisor-kernel-mm\"\n";
        assert!(depends_on_crate(renamed_subtable, "rvisor-kernel-mm"));

        let multiline_array = "[dependencies]\nfoo = { version = \"1\", features = \n[\"a\"] }\nrvisor-kernel-mm = { workspace = true }\n";
        assert!(depends_on_crate(multiline_array, "rvisor-kernel-mm"));

        let metadata_false_positive =
            "[package.metadata.foo.dependencies]\nrvisor-kernel-platform = true\n";
        assert!(!depends_on_crate(
            metadata_false_positive,
            "rvisor-kernel-platform"
        ));

        let after_array_table = "[dependencies]\nfoo = { workspace = true }\n[[bin]]\nname = \"rvisor-kernel-mm\"\npackage = \"rvisor-kernel-platform\"\n";
        assert!(!depends_on_crate(
            after_array_table,
            "rvisor-kernel-platform"
        ));
    }

    #[test]
    fn forbid_unsafe_scanner_handles_long_headers_and_comments() {
        let mut long_header = String::new();
        for i in 0..25 {
            long_header.push_str(&format!("// Copyright line {i}\n"));
        }
        long_header.push_str("/* outer /* nested */ comment */\n");
        long_header.push_str("//! crate doc\n");
        long_header.push_str("#![doc = \"See ] and [ here\"]\n");
        long_header.push_str("#![doc = r#\"Raw [string] with ]\"#]\n");
        long_header.push_str("#![allow(\n // tracking [123\n dead_code\n)]\n");
        long_header.push_str("#![forbid(unsafe_code, missing_docs)]\nfn main() {}\n");
        assert!(has_forbid_unsafe_attr(&long_header));
        assert!(has_forbid_unsafe_attr("#![forbid(unsafe_code,)]\n"));

        assert!(!has_forbid_unsafe_attr(
            "// #![forbid(unsafe_code)]\nfn main() {}\n"
        ));
        assert!(!has_forbid_unsafe_attr(
            "/* unclosed comment #![forbid(unsafe_code)]\n"
        ));
        assert!(!has_forbid_unsafe_attr(
            "fn main() {}\n#![forbid(unsafe_code)]\n"
        ));
    }

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = env::temp_dir().join(format!(
                "xtask-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn lockfile_is_behind_only_when_it_alone_has_an_uncommitted_change() {
        let scratch = ScratchDir::new("lockfile");
        let dir = scratch.0.join("repo");
        fs::create_dir_all(dir.join("crates/a")).unwrap();
        fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(dir.join("crates/a/Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(lockfile_behind_manifests(&dir), None, "not a checkout");

        // The user's git configuration (hooks, templates, signing) must not reach these commands.
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .args([
                    "-c",
                    "user.name=xtask",
                    "-c",
                    "user.email=xtask@example.invalid",
                ])
                .args(args)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let commit = |message: &str| {
            git(&["add", "."]);
            git(&["commit", "-q", "-m", message]);
        };
        git(&["init", "-q"]);
        // The user's configuration may hide untracked files; the check must still see them.
        git(&["config", "status.showUntrackedFiles", "no"]);
        assert_eq!(
            lockfile_behind_manifests(&dir),
            Some(false),
            "all of it is new"
        );
        let below = dir.join("crates");
        assert_eq!(lockfile_behind_manifests(&below), None, "not the top");
        commit("base");
        assert_eq!(lockfile_behind_manifests(&dir), Some(false));

        let stale = "version = 4\n# an edge cargo added\n";
        fs::write(dir.join("Cargo.lock"), stale).unwrap();
        assert_eq!(lockfile_behind_manifests(&dir), Some(true));
        git(&["add", "Cargo.lock"]);
        assert_eq!(
            lockfile_behind_manifests(&dir),
            Some(true),
            "staged is not committed"
        );

        let pending = "work in progress";
        fs::write(
            dir.join("crates/a/Cargo.toml"),
            "[package]\n[dependencies]\n",
        )
        .unwrap();
        assert_eq!(
            lockfile_behind_manifests(&dir),
            Some(false),
            "{pending}: a crate"
        );
        git(&["checkout", "-q", "--", "crates/a/Cargo.toml"]);
        assert_eq!(lockfile_behind_manifests(&dir), Some(true));

        fs::write(dir.join("Cargo.toml"), "[workspace]\nresolver = \"3\"\n").unwrap();
        assert_eq!(
            lockfile_behind_manifests(&dir),
            Some(false),
            "{pending}: the root"
        );
        git(&["checkout", "-q", "--", "Cargo.toml"]);

        fs::create_dir_all(dir.join("crates/b")).unwrap();
        fs::write(dir.join("crates/b/Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(
            lockfile_behind_manifests(&dir),
            Some(false),
            "{pending}: a new crate"
        );

        commit("dependency");
        assert_eq!(lockfile_behind_manifests(&dir), Some(false));
    }

    #[test]
    fn collect_crate_roots_discovers_subdir_main_and_skips_helpers() {
        let dir = env::temp_dir().join(format!("xtask-roots-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/bin/tool")).unwrap();
        fs::create_dir_all(dir.join("tests/common")).unwrap();
        fs::create_dir_all(dir.join("tests/suite")).unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
        fs::write(dir.join("src/bin/tool/main.rs"), "").unwrap();
        fs::write(dir.join("tests/common/mod.rs"), "").unwrap();
        fs::write(dir.join("tests/suite/main.rs"), "").unwrap();
        fs::write(dir.join("tests/basic.rs"), "").unwrap();

        let roots = collect_crate_roots(&dir).unwrap();
        let rels: Vec<String> = roots
            .iter()
            .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned())
            .collect();
        let _ = fs::remove_dir_all(&dir);

        assert!(rels.contains(&"src/lib.rs".to_owned()));
        assert!(rels.contains(&"src/bin/tool/main.rs".to_owned()));
        assert!(rels.contains(&"tests/suite/main.rs".to_owned()));
        assert!(rels.contains(&"tests/basic.rs".to_owned()));
        assert!(!rels.contains(&"tests/common/mod.rs".to_owned()));
    }

    #[test]
    fn workspace_dependency_rule_5_enforced() {
        let ok = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nfoo = { workspace = true, features = [\"a\"] }\nbar.workspace = true\nmulti1 = { workspace = true, features = [\n    \"a\",\n    \"b\",\n] }\nmulti2 = {\n    workspace = true,\n    features = [\"a\"],\n}\n[dev-dependencies.baz]\nworkspace = true\n";
        assert!(check_workspace_deps_toml(Path::new("Cargo.toml"), ok).is_ok());

        for bad in [
            "[dependencies]\nserde = \"1.0\"\n",
            "[dependencies]\nserde = { version = \"1.0\" }\n",
            "[dependencies]\nserde = {\n    version = \"1.0\",\n    features = [\"derive\"],\n}\n",
            "[dependencies]\nfoo = { version = \"1.0\", features = [\"a\", \"x, workspace = true, y\"] }\n",
            "[dev-dependencies]\nfoo = { path = \"../foo\" }\n",
            "[build-dependencies]\nbar = { git = \"https://example.com/bar\" }\n",
            "[dependencies.baz]\nversion = \"0.1\"\n",
            "[target.'cfg(unix)'.dependencies]\nlibc.version = \"0.2\"\n",
        ] {
            assert!(
                check_workspace_deps_toml(Path::new("Cargo.toml"), bad).is_err(),
                "expected Rule 5 violation for:\n{bad}"
            );
        }
    }

    #[test]
    fn toolchain_dockerfile_alignment_check_works() {
        let tc = "[toolchain]\nchannel = \"1.100.0\"\ncomponents = [\"rustfmt\"]\n";
        let df_ok = "FROM rust:1.100.0-slim-bookworm\nWORKDIR /work\n";
        let df_platform =
            "FROM --platform=linux/arm64 rust:1.100.0-slim-bookworm AS builder\nWORKDIR /work\n";
        let df_bad = "FROM rust:1.96-slim-bookworm\nWORKDIR /work\n";
        assert!(check_toolchain_dockerfile_match(tc, df_ok).is_ok());
        assert!(check_toolchain_dockerfile_match(tc, df_platform).is_ok());
        assert!(check_toolchain_dockerfile_match(tc, df_bad).is_err());
        assert!(check_toolchain_dockerfile_match("channel = \"\"\n", df_ok).is_err());

        let gpu_ok = "FROM almalinux:8\nARG RUST_TOOLCHAIN=1.100.0\n";
        let gpu_quoted = "FROM almalinux:8\nARG RUST_TOOLCHAIN=\"1.100.0\"\n";
        let gpu_bad = "FROM almalinux:8\nARG RUST_TOOLCHAIN=1.96.0\n";
        let gpu_missing = "FROM almalinux:8\n";
        assert!(
            check_toolchain_arg_dockerfile_match(
                tc,
                gpu_ok,
                gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
            )
            .is_ok()
        );
        assert!(
            check_toolchain_arg_dockerfile_match(
                tc,
                gpu_quoted,
                gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
            )
            .is_ok()
        );
        assert!(
            check_toolchain_arg_dockerfile_match(
                tc,
                gpu_bad,
                gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
            )
            .is_err()
        );
        assert!(
            check_toolchain_arg_dockerfile_match(
                tc,
                gpu_missing,
                gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
            )
            .is_err()
        );
        verify_toolchain_alignment(&workspace_root()).unwrap();
    }

    #[test]
    fn parse_fixture_args_handles_flags() {
        let parse = |args: &[&str]| {
            parse_fixture_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(
            parse(&[]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::Auto,
                ubuntu: false,
                vivid: false,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--arch", "arm64"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::Arm64,
                ubuntu: false,
                vivid: false,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--arch", "x86_64"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::X86_64,
                ubuntu: false,
                vivid: false,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--ubuntu", "--arch", "all"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::All,
                ubuntu: true,
                vivid: false,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--ubuntu"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::Auto,
                ubuntu: true,
                vivid: false,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--vivid", "--arch", "x86_64"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::X86_64,
                ubuntu: false,
                vivid: true,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--vivid", "--arch", "arm64"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::Arm64,
                ubuntu: false,
                vivid: true,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&["--vivid", "--arch", "all"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::All,
                ubuntu: false,
                vivid: true,
                vivid_initrd: false,
                vivid_agent: None,
            }
        );
        assert_eq!(
            parse(&[
                "--vivid",
                "--ubuntu",
                "--arch",
                "x86_64",
                "--vivid-agent",
                "/tmp/agent",
            ])
            .unwrap(),
            FixtureArgs {
                arch: FixtureArch::X86_64,
                ubuntu: true,
                vivid: true,
                vivid_initrd: false,
                vivid_agent: Some(PathBuf::from("/tmp/agent")),
            }
        );
        assert_eq!(
            parse(&["--vivid", "--vivid-agent=/tmp/agent2"]).unwrap(),
            FixtureArgs {
                arch: FixtureArch::Auto,
                ubuntu: false,
                vivid: true,
                vivid_initrd: false,
                vivid_agent: Some(PathBuf::from("/tmp/agent2")),
            }
        );
        assert!(parse(&["--vivid", "--arch", "all", "--vivid-agent", "built"]).is_ok());
        assert!(parse(&["--vivid", "--vivid-initrd"]).unwrap().vivid_initrd);
        assert!(parse(&["--vivid-initrd"]).is_err());
        assert!(parse(&["--vivid-agent", "/tmp/agent"]).is_err());
        assert!(parse(&["--vivid", "--vivid-agent"]).is_err());
        assert!(parse(&["--vivid", "--vivid-agent="]).is_err());
        let err_all_agent =
            parse(&["--vivid", "--arch", "all", "--vivid-agent", "/tmp/agent"]).unwrap_err();
        assert!(
            err_all_agent.contains("--vivid-agent") && err_all_agent.contains("--arch all"),
            "unexpected error: {err_all_agent}"
        );
        assert!(parse(&["--arch", "riscv64"]).is_err());
    }

    #[test]
    fn download_pinned_from_takes_the_first_source_with_the_pinned_bytes() {
        let scratch = ScratchDir::new("sources");
        let dir = &scratch.0;
        let url = |name: &str| format!("file://{}", dir.join(name).display());
        fs::write(dir.join("other"), b"other\n").unwrap();
        fs::write(dir.join("pinned"), b"hello\n").unwrap();
        let sha256 = "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03";

        let dst = dir.join("dst");
        download_pinned_from(
            &[&url("missing"), &url("other"), &url("pinned")],
            sha256,
            &dst,
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"hello\n");
        download_pinned_from(&[&url("missing")], sha256, &dst).unwrap();

        use std::os::unix::fs::PermissionsExt;
        struct Writable<'a>(&'a Path);
        impl Drop for Writable<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let seeded = dir.join("seeded");
        fs::create_dir(&seeded).unwrap();
        let cached = seeded.join("cached");
        fs::write(&cached, b"hello\n").unwrap();
        let reused = {
            let _writable_again = Writable(&seeded);
            fs::set_permissions(&seeded, fs::Permissions::from_mode(0o555)).unwrap();
            download_pinned_from(&[&url("missing")], sha256, &cached)
        };
        reused.unwrap();
        assert!(!download_lock_path(&cached).exists());

        let none = dir.join("none");
        fs::write(&none, b"stale\n").unwrap();
        let err =
            download_pinned_from(&[&url("missing"), &url("other")], sha256, &none).unwrap_err();
        assert!(
            err.contains("missing") && err.contains("; then sha256 mismatch"),
            "{err}"
        );
        assert!(!none.exists());
        let left: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_stale_download_is_not_removed_while_another_run_holds_its_lock() {
        use std::sync::mpsc::{self, RecvTimeoutError};
        let scratch = ScratchDir::new("repair");
        let dir = &scratch.0;
        let sha256 = "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03";
        let dst = &dir.join("dst");
        fs::write(dst, b"stale\n").unwrap();
        let missing = format!("file://{}", dir.join("missing").display());
        let missing = missing.as_str();

        // The lock is taken inside the scope, so a failed assertion lets go of it before the
        // scope joins the download.
        thread::scope(|scope| {
            let held = lock_download(dst).unwrap();
            let (done, waiter) = mpsc::channel();
            scope.spawn(move || {
                let _ = done.send(download_pinned_from(&[missing], sha256, dst));
            });
            assert_eq!(
                waiter.recv_timeout(std::time::Duration::from_millis(250)),
                Err(RecvTimeoutError::Timeout)
            );

            let repaired = dir.join("repaired");
            fs::write(&repaired, b"hello\n").unwrap();
            fs::rename(&repaired, dst).unwrap();
            drop(held);

            waiter.recv().unwrap().unwrap();
        });
        assert_eq!(fs::read(dst).unwrap(), b"hello\n");
    }

    #[test]
    fn sha256_bytes_hashes_known_inputs() {
        assert_eq!(
            sha256_bytes(b"").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"hello\n").unwrap(),
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
    }

    #[test]
    fn check_static_elf_rejects_interp_dynamic_and_wrong_machine() {
        let elf = |machine: u16, p_type: u32| {
            let mut b = vec![0u8; 64 + 56];
            b[..6].copy_from_slice(b"\x7fELF\x02\x01");
            b[18..20].copy_from_slice(&machine.to_le_bytes());
            b[32..40].copy_from_slice(&64u64.to_le_bytes());
            b[54..56].copy_from_slice(&56u16.to_le_bytes());
            b[56..58].copy_from_slice(&1u16.to_le_bytes());
            b[64..68].copy_from_slice(&p_type.to_le_bytes());
            b
        };
        assert!(check_static_elf(&elf(EM_X86_64, 1), EM_X86_64).is_ok());
        assert!(check_static_elf(&elf(EM_X86_64, 1), EM_AARCH64).is_err());
        assert!(check_static_elf(&elf(EM_AARCH64, 2), EM_AARCH64).is_err());
        assert!(check_static_elf(&elf(EM_AARCH64, 3), EM_AARCH64).is_err());
        assert!(check_static_elf(&elf(EM_AARCH64, 1)[..66], EM_AARCH64).is_err());
    }

    #[test]
    fn workspace_is_the_checkout_xtask_runs_in_not_the_one_it_was_built_in() {
        let built = Path::new("/built/crates/xtask");
        let from = |running: Option<&str>| workspace_root_from(running.map(PathBuf::from), built);
        assert_eq!(from(Some("/running/crates/xtask")), Path::new("/running"));
        assert_eq!(from(None), Path::new("/built"));
        // Run by another crate's test, the variable names that crate.
        assert_eq!(
            from(Some("/running/crates/rvisor-bench")),
            Path::new("/built")
        );
    }

    #[test]
    fn test_args_route_integration_test_files_to_double_dash_test() {
        let root = workspace_root();
        let args = build_cargo_test_args(
            &root,
            "rvisor-kernel-arch",
            &["acceptance_a1".to_owned(), "a1_signal".to_owned()],
        );
        assert_eq!(
            args,
            vec![
                "test",
                "-p",
                "rvisor-kernel-arch",
                "--test",
                "acceptance_a1",
                "--",
                "--include-ignored",
                "a1_signal",
            ]
        );
    }

    #[test]
    fn select_storage_benches_defaults_filters_dedups_and_rejects_unknown() {
        let select = |args: &[&str]| {
            select_storage_benches(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
        };

        assert_eq!(
            select(&[]).unwrap(),
            vec![
                ("rvisor-image", "storage_runsc_bench"),
                ("rvisor-warden", "snapshot_runsc_bench"),
                ("rvisor-infra-volume", "v7_workload_bench"),
            ]
        );
        assert_eq!(
            select(&["v7_workload_bench"]).unwrap(),
            vec![("rvisor-infra-volume", "v7_workload_bench")]
        );
        assert_eq!(
            select(&[
                "v7_workload_bench",
                "storage_runsc_bench",
                "v7_workload_bench",
            ])
            .unwrap(),
            vec![
                ("rvisor-infra-volume", "v7_workload_bench"),
                ("rvisor-image", "storage_runsc_bench"),
            ]
        );

        let err = select(&["--no-such-bench"]).unwrap_err();
        assert!(err.contains("--no-such-bench"), "unexpected error: {err}");
        for (_, name) in STORAGE_BENCHES {
            assert!(
                err.contains(name),
                "expected error to list `{name}`, got: {err}"
            );
        }
    }

    #[test]
    fn binary_version_tag_matches_rvisor_protocol() {
        verify_binary_version_alignment(&workspace_root()).unwrap();
        assert!(
            check_binary_version_tag_match("pub const BINARY_VERSION_TAG: &str = \"v1\";\n", "v1")
                .is_ok()
        );
        assert!(
            check_binary_version_tag_match("pub const BINARY_VERSION_TAG: &str = \"v2\";\n", "v1")
                .is_err()
        );
        assert!(check_binary_version_tag_match("// missing\n", "v1").is_err());
    }

    #[test]
    fn build_bench_cargo_args_routes_des_hooks_net_and_rvisor_bench() {
        let build = |args: &[&str]| {
            build_bench_cargo_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
        };

        assert_eq!(
            build(&["des"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-autoscaler",
                "--bench",
                "des_backtest",
            ]
        );
        assert_eq!(
            build(&["des", "--foo"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-autoscaler",
                "--bench",
                "des_backtest",
                "--",
                "--foo",
            ]
        );
        assert_eq!(
            build(&["des", "--", "--foo"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-autoscaler",
                "--bench",
                "des_backtest",
                "--",
                "--foo",
            ]
        );
        assert_eq!(
            build(&["des", "--"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-autoscaler",
                "--bench",
                "des_backtest",
            ]
        );

        assert_eq!(
            build(&["hooks"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-scheduler",
                "--bench",
                "hook_chain",
            ]
        );
        assert_eq!(
            build(&["hooks", "--nocapture", "--exact"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-scheduler",
                "--bench",
                "hook_chain",
                "--",
                "--nocapture",
                "--exact",
            ]
        );
        assert_eq!(
            build(&["hooks", "--", "--nocapture"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-scheduler",
                "--bench",
                "hook_chain",
                "--",
                "--nocapture",
            ]
        );
        assert_eq!(
            build(&["hooks", "--"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-scheduler",
                "--bench",
                "hook_chain",
            ]
        );

        assert_eq!(
            build(&["net"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-edge",
                "--bench",
                "guest_tcp_3col",
            ]
        );
        assert_eq!(
            build(&["net", "--iters", "5"]),
            vec![
                "bench",
                "-p",
                "rvisor-infra-edge",
                "--bench",
                "guest_tcp_3col",
                "--",
                "--iters",
                "5",
            ]
        );

        assert_eq!(
            build(&["join", "--live"]),
            vec![
                "run",
                "--release",
                "-p",
                "rvisor-bench",
                "--",
                "join",
                "--live"
            ]
        );
    }

    #[test]
    fn gpu_bench_packages_builds_only_needed_binaries() {
        let pkgs = |subcmd: &str, args: &[&str], has_gpu: bool| {
            gpu_bench_packages(
                subcmd,
                &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
                has_gpu,
            )
        };
        assert!(pkgs("gpu", &[], false).is_empty());
        assert!(pkgs("gpu", &["--require-gpu"], false).is_empty());
        assert!(pkgs("gpu", &["--workloads=ckpt_cycle"], false).is_empty());

        assert_eq!(
            pkgs("gpu", &[], true),
            vec!["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
        );
        assert_eq!(
            pkgs("gpu", &["--require-gpu"], true),
            vec!["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
        );
        assert!(pkgs("gpu", &["--self-test"], true).is_empty());
        assert!(pkgs("gpu", &["--help"], true).is_empty());
        assert_eq!(
            pkgs("gpu", &["--rootfs", "/r"], true),
            vec!["rvisor-warden", "rvisor-warden-gpuio"]
        );
        assert_eq!(
            pkgs("gpu", &["--rootfs=/r"], true),
            vec!["rvisor-warden", "rvisor-warden-gpuio"]
        );
        assert!(
            pkgs(
                "gpu",
                &["--warden-bin", "/w", "--broker-bin", "/b", "--image", "abc"],
                true,
            )
            .is_empty()
        );
        assert!(
            pkgs(
                "gpu",
                &["--warden-bin=/w", "--broker-bin=/b", "--image=abc"],
                true,
            )
            .is_empty()
        );
        assert_eq!(
            pkgs("gpu", &["--warden-bin=/w", "--broker-bin=/b"], true),
            vec!["rvisor-image"]
        );
        assert_eq!(
            pkgs(
                "gpu",
                &[
                    "--warden-bin",
                    "/w",
                    "--broker-bin",
                    "/b",
                    "--image",
                    "abc",
                    "--workloads",
                    "ckpt_cycle",
                ],
                true,
            ),
            vec!["rvisor-warden-gpuio"]
        );
        assert_eq!(
            pkgs(
                "gpu",
                &[
                    "--warden-bin=/w",
                    "--broker-bin=/b",
                    "--image=abc",
                    "--workloads=ckpt_cycle",
                ],
                true,
            ),
            vec!["rvisor-warden-gpuio"]
        );
        assert_eq!(
            pkgs("gpu-snapshot", &[], true),
            vec!["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
        );
        assert!(pkgs("gpu-snapshot", &["--self-test"], true).is_empty());
        for args in [
            &[
                "--warden",
                "/w",
                "--gpuio-broker",
                "/b",
                "--cuda-probe",
                "/c",
                "--uvm-probe",
                "/u",
            ][..],
            &[
                "--warden=/w",
                "--gpuio-broker=/b",
                "--cuda-probe=/c",
                "--uvm-probe=/u",
            ],
            &[
                "--warden-bin=/w",
                "--broker-bin=/b",
                "--cuda-probe=/c",
                "--uvm-probe=/u",
            ],
        ] {
            assert_eq!(pkgs("gpu-snapshot", args, true), vec!["rvisor-image"]);
        }
    }

    #[test]
    fn gpu_snapshot_packages_gated_on_nvidia_gpu() {
        let pkgs = |args: &[&str], has_gpu: bool| {
            gpu_bench_packages(
                "gpu-snapshot",
                &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
                has_gpu,
            )
        };
        assert!(pkgs(&[], false).is_empty());
        assert!(pkgs(&["--allow-unavailable"], false).is_empty());
        assert!(pkgs(&["--warden", "/w", "--gpuio-broker", "/b"], false).is_empty());
        assert!(!pkgs(&[], true).is_empty());
    }

    #[test]
    fn gpu_parity_packages_are_built_only_on_a_host_with_a_card() {
        assert!(gpu_bench_packages("gpu-parity", &[], false).is_empty());
        assert_eq!(
            gpu_bench_packages("gpu-parity", &[], true),
            ["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
        );
        assert!(gpu_bench_packages("gpu-parity", &["--help".to_owned()], true).is_empty());
    }

    #[test]
    fn gpu_snapshot_packages_builds_gpuio_for_builtin_control_even_with_broker_flag() {
        let pkgs = |args: &[&str]| {
            gpu_bench_packages(
                "gpu-snapshot",
                &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
                true,
            )
        };
        for args in [
            &["--warden", "/w", "--gpuio-broker", "/b"][..],
            &["--warden=/w", "--gpuio-broker=/b"],
            &["--warden-bin=/w", "--broker-bin=/b"],
            &["--warden=/w", "--gpuio-broker=/b", "--cuda-probe=/c"],
            &["--warden=/w", "--gpuio-broker=/b", "--uvm-probe=/u"],
        ] {
            assert_eq!(
                pkgs(args),
                vec!["rvisor-warden-gpuio", "rvisor-image"],
                "args={args:?}"
            );
        }
    }
}
