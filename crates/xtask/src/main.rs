#![forbid(unsafe_code)]

//! Repository automation tool (`cargo xtask <command>`).
//!
//! Commands:
//! - `check`: policy checks, rustfmt, workspace check, and clippy `-D warnings`
//! - `test <crate> [filter...]`: runs unit tests and acceptance tests (`--include-ignored`)
//! - `linux-test <crate> [filter...] [--unconfined] [--rebuild]`: runs `<crate>`'s tests on Linux
//!   (natively on Linux; inside the arm64 Linux dev container on macOS)
//! - `conform [test]`: runs the conformance harness (`rvisor-conformance`)
//! - `bench <name> [args...]`: runs benchmarks and scoreboards (`rvisor-bench`)
//! - `fixtures`: builds the musl-static arm64 gate test binaries under `target/fixtures/`

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

const DEV_IMAGE_TAG: &str = "rvisor-dev:arm64";
const DEV_DOCKERFILE: &str = "docker/dev.Dockerfile";
const MUSL_ARM64_TARGET: &str = "aarch64-unknown-linux-musl";
const MUSL_X86_64_TARGET: &str = "x86_64-unknown-linux-musl";

/// Crates permitted to contain `unsafe` code (repo rule 5).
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
        "fixtures" => cmd_fixtures(&root, &args[1..]),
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
         \x20 conform [args...]                      Run conformance suite (rvisor-conformance)\n\
         \x20 bench <name> [args...]                 Run benchmark or scoreboard (e.g. `bench join`)\n\
         \x20 fixtures [--arch arm64|x86_64|all]     Build musl-static gate test fixtures"
    );
}

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("xtask lives under <workspace>/crates/xtask")
        .to_path_buf()
}

fn cmd_check(root: &Path) -> Result<(), String> {
    println!("==> Checking repository crate policies (unsafe allowlist & Rule H1 DAG)");
    verify_repo_policies(root)?;

    println!("==> Checking formatting (cargo fmt --all -- --check)");
    run_checked(
        Command::new("cargo")
            .current_dir(root)
            .args(["fmt", "--all", "--", "--check"]),
        "cargo fmt",
    )?;

    println!("==> Checking workspace targets (cargo check --workspace --all-targets)");
    run_checked(
        Command::new("cargo")
            .current_dir(root)
            .args(["check", "--workspace", "--all-targets"]),
        "cargo check",
    )?;

    println!("==> Running clippy (cargo clippy --workspace --all-targets -- -D warnings)");
    run_checked(
        Command::new("cargo").current_dir(root).args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]),
        "cargo clippy",
    )?;

    println!("==> All checks passed.");
    Ok(())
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
        .args(["run", "-p", "rvisor-conformance", "--"])
        .args(args);
    run_checked(&mut cmd, "cargo xtask conform")
}

fn cmd_bench(root: &Path, args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: cargo xtask bench <name> [args...] (try `cargo xtask bench list` or `cargo xtask bench join`)".into());
    }
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["run", "-p", "rvisor-bench", "--"])
        .args(args);
    run_checked(&mut cmd, "cargo xtask bench")
}

struct FixtureDirs {
    arm64: PathBuf,
    x86_64: Option<PathBuf>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum FixtureArch {
    Arm64,
    X86_64,
    All,
    Auto,
}

fn parse_fixture_arch(args: &[String]) -> Result<FixtureArch, String> {
    let mut arch = FixtureArch::Auto;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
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
            other => {
                return Err(format!(
                    "unknown `fixtures` argument `{other}` (usage: cargo xtask fixtures [--arch arm64|x86_64|all])"
                ));
            }
        }
        i += 1;
    }
    Ok(arch)
}

fn cmd_fixtures(root: &Path, args: &[String]) -> Result<(), String> {
    let arch = parse_fixture_arch(args)?;
    match arch {
        FixtureArch::Arm64 => {
            let out_dir = build_arm64_fixtures(root)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                out_dir.display()
            );
        }
        FixtureArch::X86_64 => {
            let out_dir = build_x86_64_fixtures(root)?;
            println!(
                "==> Built musl-static x86_64 fixtures in {}",
                out_dir.display()
            );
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
        }
        FixtureArch::Auto => {
            let dirs = build_fixtures(root)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                dirs.arm64.display()
            );
            if let Some(x86_dir) = dirs.x86_64 {
                println!(
                    "==> Built musl-static x86_64 fixtures in {}",
                    x86_dir.display()
                );
            } else {
                println!(
                    "==> Skipped x86_64 fixture (`{MUSL_X86_64_TARGET}` not installed; run `rustup target add {MUSL_X86_64_TARGET}` to enable)"
                );
            }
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
    let arm64 = build_arm64_fixtures(root)?;
    let x86_64 = if has_rust_target(MUSL_X86_64_TARGET) {
        Some(build_x86_64_fixtures(root)?)
    } else {
        None
    };
    Ok(FixtureDirs { arm64, x86_64 })
}

fn build_arm64_fixtures(root: &Path) -> Result<PathBuf, String> {
    let out_dir = root
        .join("target")
        .join("fixtures")
        .join("aarch64-linux-musl");
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;

    let fixtures = [
        ("fixtures/spinloop.rs", "spinloop"),
        (
            "fixtures/spinloop_raw_sigaction.rs",
            "spinloop-raw-sigaction",
        ),
    ];

    if has_rust_target(MUSL_ARM64_TARGET) {
        for (src_rel, bin_name) in fixtures {
            compile_musl_fixture(root, MUSL_ARM64_TARGET, src_rel, &out_dir.join(bin_name))?;
        }
        return Ok(out_dir);
    }

    if cfg!(target_os = "macos") {
        ensure_dev_image(root, false)?;
        for (src_rel, bin_name) in fixtures {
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
                MUSL_ARM64_TARGET,
                "-C",
                "linker=rust-lld",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-O",
                "-o",
                &format!("/work/target/fixtures/aarch64-linux-musl/{bin_name}"),
                src_rel,
            ]);
            run_checked(&mut docker, &format!("docker build fixture {bin_name}"))?;
        }
        return Ok(out_dir);
    }

    Err(format!(
        "Rust target `{MUSL_ARM64_TARGET}` is not installed. Run `rustup target add {MUSL_ARM64_TARGET}`."
    ))
}

fn build_x86_64_fixtures(root: &Path) -> Result<PathBuf, String> {
    let out_dir = root
        .join("target")
        .join("fixtures")
        .join("x86_64-linux-musl");
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;

    if has_rust_target(MUSL_X86_64_TARGET) {
        compile_musl_fixture(
            root,
            MUSL_X86_64_TARGET,
            "fixtures/spinloop.rs",
            &out_dir.join("spinloop"),
        )?;
        return Ok(out_dir);
    }

    Err(format!(
        "Rust target `{MUSL_X86_64_TARGET}` is not installed. Run `rustup target add {MUSL_X86_64_TARGET}`."
    ))
}

fn compile_musl_fixture(
    root: &Path,
    target: &str,
    src_rel: &str,
    dst: &Path,
) -> Result<(), String> {
    let src = root.join(src_rel);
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
    cmd.arg(dst).arg(&src);
    let label = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    run_checked(&mut cmd, &format!("build fixture {target}/{label}"))
}

fn has_rust_target(target: &str) -> bool {
    let Ok(output) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.trim() == target)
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

/// Verify repo rule 5 (`#![forbid(unsafe_code)]` outside allowlist) and Rule H1
/// (no kernel crate `abi..sys` depends on `rvisor-kernel-platform`).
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

        // Rule 5: check `#![forbid(unsafe_code)]` in every root source file outside allowlist.
        if !UNSAFE_ALLOWLIST.contains(&name) {
            for rel in ["src/lib.rs", "src/main.rs", "build.rs"] {
                let path = crate_dir.join(rel);
                if path.is_file() {
                    let text = fs::read_to_string(&path)
                        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                    if !has_forbid_unsafe_attr(&text) {
                        return Err(format!(
                            "repo rule 5 violation: {} must contain `#![forbid(unsafe_code)]`",
                            path.display()
                        ));
                    }
                }
            }
        }

        // Rule 1 & Rule H1: kernel crates abi..sys must follow strict top-down DAG order
        // and must never depend on rvisor-kernel-platform.
        if let Some(pos) = KERNEL_H1_CRATES.iter().position(|&k| k == name) {
            let cargo_toml = crate_dir.join("Cargo.toml");
            let text = fs::read_to_string(&cargo_toml)
                .map_err(|e| format!("failed to read {}: {e}", cargo_toml.display()))?;
            check_kernel_dag_toml(&cargo_toml, pos, &text)?;
        }
    }

    Ok(())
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

fn has_forbid_unsafe_attr(source: &str) -> bool {
    source
        .lines()
        .take(10)
        .any(|line| line.trim() == "#![forbid(unsafe_code)]")
}

fn depends_on_crate(cargo_toml: &str, dep_name: &str) -> bool {
    let mut in_deps = false;
    for raw in cargo_toml.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_deps = line == "[dependencies]"
                || line == "[build-dependencies]"
                || line.ends_with(".dependencies]");
            continue;
        }
        if in_deps
            && let Some((key, _)) = line.split_once('=')
            && key.trim() == dep_name
        {
            return true;
        }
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
        let dev_dep_toml = "[dev-dependencies]\nrvisor-kernel-platform = { workspace = true }\n";
        assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, dev_dep_toml).is_ok());
    }

    #[test]
    fn parse_fixture_arch_handles_flags() {
        assert_eq!(parse_fixture_arch(&[]).unwrap(), FixtureArch::Auto);
        assert_eq!(
            parse_fixture_arch(&["--arch".into(), "arm64".into()]).unwrap(),
            FixtureArch::Arm64
        );
        assert_eq!(
            parse_fixture_arch(&["--arch".into(), "x86_64".into()]).unwrap(),
            FixtureArch::X86_64
        );
        assert_eq!(
            parse_fixture_arch(&["--arch".into(), "all".into()]).unwrap(),
            FixtureArch::All
        );
        assert!(parse_fixture_arch(&["--arch".into(), "riscv64".into()]).is_err());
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
}
