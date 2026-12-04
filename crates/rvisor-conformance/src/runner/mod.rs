#![forbid(unsafe_code)]

//! Parallel, isolated test runner supporting `native`, `rvisor`, and `runsc`
//! execution backends.
//!
//! Shared-machine isolation guarantees:
//! - Every test execution gets a fresh unique temporary directory (for
//!   `TEST_TMPDIR`, `TMPDIR`, stdout/stderr logs, and warden sockets/blobs), cleaned up automatically via RAII [`Drop`].
//! - Every spawned child is tracked by explicit `std::process::Child` handle
//!   inside an RAII drop guard; on timeout or drop, descendants discovered
//!   exclusively via `/proc/<child_pid>/task/*/children` and the tracked child
//!   itself are terminated and reaped (never killing by process name).

mod classify;
mod discover;
mod exec_native;
mod exec_runsc;
mod exec_rvisor;
mod platform;
mod proc_tree;

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::catalog::{Category, Preset, Tier};
use crate::elf::verify_static_elf;
use crate::gtest::{parse_gtest_list, parse_gtest_stdout};

pub use self::classify::{BinaryRunResult, BinaryStatus};
pub use self::discover::{
    DiscoveredBinary, detect_runsc_version, discover_binaries, validate_runner,
};
pub use self::platform::{
    RunnerKind, WardenMode, check_rvisor_platform_prereqs, parse_rvisor_platforms,
    resolve_rvisor_platform,
};
pub(crate) use self::proc_tree::ChildGuard;
pub use self::proc_tree::TempDir;

use self::classify::{build_diagnostics, classify_binary_status, error_result};
use self::exec_native::run_native;
use self::exec_runsc::run_runsc;
use self::exec_rvisor::{run_rvisor_control_socket, run_rvisor_direct, stage_guest_root};

/// Configuration for executing a suite of static test binaries.
#[derive(Clone, Debug)]
pub struct RunConfig {
    pub bins_dir: PathBuf,
    pub runner: RunnerKind,
    pub jobs: usize,
    pub timeout: Duration,
    pub filter: Option<String>,
    pub tier: Option<Tier>,
    pub preset: Option<Preset>,
    pub category: Option<Category>,
    pub gtest_filter: Option<String>,
    pub verify_static: bool,
    pub extra_args: Vec<String>,
}

/// Execute all matching test binaries in parallel and return sorted results.
pub fn run_suite(cfg: &RunConfig) -> Result<(Vec<BinaryRunResult>, u64), String> {
    validate_runner(&cfg.runner)?;
    let binaries = discover_binaries(
        &cfg.bins_dir,
        cfg.tier,
        cfg.preset,
        cfg.category,
        cfg.filter.as_deref(),
    )?;
    if binaries.is_empty() {
        return Err(format!(
            "no executable test binaries matched under {}",
            cfg.bins_dir.display()
        ));
    }

    let total_start = Instant::now();
    let total = binaries.len();
    let next_idx = AtomicUsize::new(0);
    let completed = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(total));
    let jobs = cfg.jobs.max(1).min(total);

    thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    let bin = &binaries[i];
                    let res = run_one_binary(bin, cfg);
                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if done.is_multiple_of(20)
                        || done == total
                        || !matches!(res.status, BinaryStatus::Passed | BinaryStatus::Skipped)
                    {
                        eprintln!(
                            "[run {done}/{total}] {} -> {} (pass={} fail={} skip={} crash={} not_run={} {}ms)",
                            res.name,
                            res.status.as_str(),
                            res.passed,
                            res.failed,
                            res.skipped,
                            res.crashed,
                            res.not_run,
                            res.duration_ms
                        );
                    }
                    results.lock().unwrap().push(res);
                }
            });
        }
    });

    let mut out = results.into_inner().unwrap();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((out, total_start.elapsed().as_millis() as u64))
}

/// Run a single test binary with full isolation and parse its GoogleTest results.
pub fn run_one_binary(bin: &DiscoveredBinary, cfg: &RunConfig) -> BinaryRunResult {
    let start = Instant::now();

    if cfg.verify_static
        && let Err(e) = verify_static_elf(&bin.path, None)
    {
        return BinaryRunResult {
            name: bin.name.clone(),
            tier: bin.tier,
            categories: bin.categories.clone(),
            status: BinaryStatus::Error,
            exit_code: None,
            signal: None,
            timed_out: false,
            duration_ms: start.elapsed().as_millis() as u64,
            passed: 0,
            failed: 0,
            skipped: 0,
            crashed: 0,
            not_run: 0,
            subtests: Vec::new(),
            parser_source: "elf_verify".into(),
            diagnostics: Some(e),
        };
    }

    let tmp = match TempDir::new(&format!("rvisor-conform-{}", sanitize_prefix(&bin.name))) {
        Ok(t) => t,
        Err(e) => {
            return error_result(bin, start, e);
        }
    };
    let test_tmpdir = tmp.path().join("tmpdir");
    if let Err(e) = fs::create_dir_all(&test_tmpdir) {
        return error_result(bin, start, format!("create TEST_TMPDIR failed: {e}"));
    }

    let stdout_path = tmp.path().join("stdout.log");
    let stderr_path = tmp.path().join("stderr.log");

    let mut args = Vec::new();
    if let Some(gf) = &cfg.gtest_filter {
        args.push(format!("--gtest_filter={gf}"));
    }
    args.extend(cfg.extra_args.iter().cloned());

    let abs_binary = fs::canonicalize(&bin.path).unwrap_or_else(|_| bin.path.clone());
    let listed = list_cases(&abs_binary, &args, tmp.path(), cfg.timeout);
    if listed.is_none() {
        eprintln!(
            "[run] {}: --gtest_list_tests failed; its total is only what the run reported",
            bin.name
        );
    }
    let cases = listed.as_deref().unwrap_or_default();
    let abs_bins_dir = fs::canonicalize(&cfg.bins_dir).unwrap_or_else(|_| cfg.bins_dir.clone());

    let exec_outcome = match &cfg.runner {
        RunnerKind::Native => run_native(
            &abs_binary,
            &args,
            &test_tmpdir,
            &abs_bins_dir,
            &stdout_path,
            &stderr_path,
            cfg.timeout,
        ),
        RunnerKind::Rvisor {
            warden_bin,
            mode: WardenMode::Direct,
            platform,
            busybox,
        } => {
            let abs_warden = fs::canonicalize(warden_bin).unwrap_or_else(|_| warden_bin.clone());
            let root = tmp.path().join("root");
            let helpers = bin
                .categories
                .contains(&Category::NeedsHelpers)
                .then(|| abs_bins_dir.join("helpers"));
            stage_guest_root(&root, &abs_binary, helpers.as_deref(), busybox.as_deref()).and_then(
                |guest_binary| {
                    run_rvisor_direct(
                        &abs_warden,
                        platform.as_deref(),
                        &root,
                        &guest_binary,
                        &args,
                        &test_tmpdir,
                        &stdout_path,
                        &stderr_path,
                        cfg.timeout,
                    )
                },
            )
        }
        RunnerKind::Rvisor {
            warden_bin,
            mode: WardenMode::ControlSocket,
            platform,
            ..
        } => {
            let abs_warden = fs::canonicalize(warden_bin).unwrap_or_else(|_| warden_bin.clone());
            run_rvisor_control_socket(
                &abs_warden,
                platform.as_deref(),
                &abs_binary,
                &bin.name,
                &args,
                &test_tmpdir,
                &abs_bins_dir,
                tmp.path(),
                &stdout_path,
                &stderr_path,
                cfg.timeout,
            )
        }
        RunnerKind::Runsc {
            runsc_bin,
            platform,
        } => run_runsc(
            runsc_bin,
            platform.as_deref(),
            &abs_binary,
            &args,
            &test_tmpdir,
            &abs_bins_dir,
            tmp.path(),
            &stdout_path,
            &stderr_path,
            cfg.timeout,
        ),
    };

    let duration_ms = start.elapsed().as_millis() as u64;
    let exec = match exec_outcome {
        Ok(e) => e,
        Err(err) => {
            let parsed = parse_gtest_stdout(cases, "", false, None);
            return BinaryRunResult {
                not_run: parsed.not_run,
                subtests: parsed.subtests,
                ..error_result(bin, start, err)
            };
        }
    };

    let stdout_text = read_capped(&stdout_path, STDOUT_CAP);
    if stdout_text.len() >= STDOUT_CAP {
        eprintln!(
            "[run] {}: stdout cut at {STDOUT_CAP} bytes; cases after that count as not run",
            bin.name
        );
    }
    let stderr_text = read_capped(&stderr_path, 512 * 1024);

    let parsed = parse_gtest_stdout(cases, &stdout_text, exec.timed_out, exec.signal);

    let status = classify_binary_status(&exec, &parsed);
    let diagnostics = build_diagnostics(&exec, &parsed, &stdout_text, &stderr_text, status);

    BinaryRunResult {
        name: bin.name.clone(),
        tier: bin.tier,
        categories: bin.categories.clone(),
        status,
        exit_code: exec.exit_code,
        signal: exec.signal,
        timed_out: exec.timed_out,
        duration_ms,
        passed: parsed.passed,
        failed: parsed.failed,
        skipped: parsed.skipped,
        crashed: parsed.crashed + parsed.timed_out,
        not_run: parsed.not_run,
        subtests: parsed.subtests,
        parser_source: match listed {
            Some(_) => parsed.source.to_string(),
            None => format!("{}_unlisted", parsed.source),
        },
        diagnostics,
    }
}

const STDOUT_CAP: usize = 16 * 1024 * 1024;

/// The binary's case list, from `--gtest_list_tests` run natively with the same
/// arguments. It is the same for every runner, so the columns share one total per
/// binary. `None` when the binary cannot list (the total is then what was reported).
fn list_cases(
    binary: &Path,
    args: &[String],
    work_dir: &Path,
    timeout: Duration,
) -> Option<Vec<String>> {
    let list_path = work_dir.join("cases.list");
    let list_file = File::create(&list_path).ok()?;
    let child = Command::new(binary)
        .arg("--gtest_list_tests")
        .args(args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(list_file))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let listed = ChildGuard::new(child).wait_with_timeout(timeout.min(Duration::from_secs(10)));
    match listed {
        Ok(Some(status)) if status.success() => {
            Some(parse_gtest_list(&read_capped(&list_path, STDOUT_CAP)))
        }
        _ => None,
    }
}

pub(super) struct ExecOutcome {
    pub(super) exit_code: Option<i32>,
    pub(super) signal: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) extra_diag: Option<String>,
}

pub(super) fn exit_status_to_outcome(status: std::process::ExitStatus) -> ExecOutcome {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    ExecOutcome {
        exit_code: status.code(),
        signal,
        timed_out: false,
        extra_diag: None,
    }
}

pub(super) fn read_capped(path: &Path, max_bytes: usize) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() < max_bytes {
        let to_read = chunk.len().min(max_bytes - buf.len());
        match f.read(&mut chunk[..to_read]) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn sanitize_prefix(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect()
}
