#![forbid(unsafe_code)]

//! Command-line interface for `rvisor-conformance`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::builder::{BuildConfig, BuildStatus, build_suite, format_duration_ms};
use crate::catalog::{Catalog, Category, Preset, Tier};
use crate::elf::{Arch, verify_static_elf};
use crate::matrix::{
    ComparisonDiff, ComparisonMatrix, HostMetadata, LoadedMatrix, PassMatrix, RunnerColumn,
    RvisorPlatformColumn,
};
use crate::runner::{
    RunConfig, RunnerKind, WardenMode, parse_rvisor_platforms, resolve_rvisor_platform, run_suite,
    validate_runner,
};
use crate::triage::{TriageConfig, run_triage};

/// Execute `rvisor-conformance` CLI arguments (excluding argv[0]).
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Err("missing subcommand (run `rvisor-conformance --help`)".into());
    };
    match cmd {
        "catalog" => cmd_catalog(&args[1..]),
        "presets" => cmd_presets(),
        "build" => cmd_build(&args[1..]),
        "run" => cmd_run(&args[1..]),
        "compare" => cmd_compare(&args[1..]),
        "diff" => cmd_diff(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "triage" => cmd_triage(&args[1..]),
        "-V" | "--version" => {
            write_stdout_ignore_broken_pipe(&format!("{}\n", crate::version_string()))
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!(
            "unknown subcommand `{other}` (expected `catalog`, `presets`, `build`, `run`, `compare`, `diff`, `verify`, or `triage`)"
        )),
    }
}

pub fn print_usage() {
    eprintln!(
        "rvisor-conformance — gVisor Linux syscall conformance harness\n\n\
         Usage:\n\
         \x20 rvisor-conformance -V | --version\n\
         \x20 rvisor-conformance catalog --gvisor-dir <path> [--arch x86_64|aarch64] [--tier <tier>] [--preset <preset>] [--category <cat>] [--filter <substr>] [--json] [--out <file>]\n\
         \x20 rvisor-conformance presets\n\
         \x20 rvisor-conformance build   --gvisor-dir <path> [--out-dir <dir>] [--cache-dir <dir>] [--arch x86_64|aarch64] [--tier <tier>] [--preset <preset>] [--category <cat>] [--filter <substr>] [--jobs <n>] [--cxx <compiler>] [--force] [--rebuild-deps]\n\
         \x20 rvisor-conformance run     [--bins-dir <dir>] [--runner native|rvisor|runsc] [--compare-runners native,runsc,rvisor|all] [--warden-bin <path>] [--warden-mode direct|control-socket] [--rvisor-platform systrap|kvm|ptrace|auto] [--rvisor-platforms <csv>] [--busybox <path>] [--runsc-bin <path>] [--runsc-platform <plat>] [--jobs <n>] [--timeout <secs>] [--tier <tier>] [--preset <preset>] [--category <cat>] [--filter <substr>] [--gtest-filter <pat>] [--matrix-md <path>] [--matrix-json <path>] [--compare <baseline.json>] [--fail-on-regression] [--no-verify-static]\n\
         \x20 rvisor-conformance compare [--native <json>] [--runsc <json>] [--rvisor <json>] [--native-reason <str>] [--runsc-reason <str>] [--rvisor-reason <str>] [--out-md <path>] [--out-json <path>]\n\
         \x20 rvisor-conformance diff    <baseline.json> <current.json> [--fail-on-regression]\n\
         \x20 rvisor-conformance verify  <binary-or-dir> [--arch x86_64|aarch64]\n\
         \x20 rvisor-conformance triage  [--bins-dir <dir>] [--rvisor-json <matrix.json>] [--jobs <n>] [--timeout <secs>] [--top <n>] [--tier <tier>] [--preset <preset>] [--category <cat>] [--filter <substr>]\n\n\
         Catalog tiers: g1-adjacent, single-thread, threaded\n\
         Presets:       tier0 (g1-adjacent), tier1 (vfs-proc), tier2 (threads-readiness-pty), tier3 (net-sockets)\n\
         Categories:    fs, net, cgroup, privileged, signal, mm, process, ipc, time, arch-specific, needs-helpers"
    );
}

fn cmd_presets() -> Result<(), String> {
    write_stdout_ignore_broken_pipe(&Preset::format_all())
}

fn parse_tier_or_preset_flag(
    val: &str,
    tier: &mut Option<Tier>,
    preset: &mut Option<Preset>,
) -> Result<(), String> {
    if let Ok(t) = Tier::parse(val) {
        *tier = Some(t);
        Ok(())
    } else if let Ok(p) = Preset::parse(val) {
        *preset = Some(p);
        Ok(())
    } else {
        Err(format!(
            "unknown tier/preset `{val}` (expected `g1-adjacent`, `single-thread`, `threaded`, or preset `tier0`/`tier1`/`vfs-proc`/`tier2`/`threads-readiness-pty`/`tier3`/`net-sockets`)"
        ))
    }
}

fn cmd_catalog(args: &[String]) -> Result<(), String> {
    let mut gvisor_dir: Option<PathBuf> = env::var_os("GVISOR_DIR").map(PathBuf::from);
    let mut arch = Arch::host()?;
    let mut tier: Option<Tier> = None;
    let mut preset: Option<Preset> = None;
    let mut category: Option<Category> = None;
    let mut filter: Option<String> = None;
    let mut json_mode = false;
    let mut out_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--gvisor-dir" => {
                gvisor_dir = Some(PathBuf::from(next_arg(args, &mut i, "--gvisor-dir")?));
            }
            "--arch" => {
                arch = Arch::parse(next_arg(args, &mut i, "--arch")?)?;
            }
            "--tier" => {
                let val = next_arg(args, &mut i, "--tier")?;
                parse_tier_or_preset_flag(val, &mut tier, &mut preset)?;
            }
            "--preset" => {
                preset = Some(Preset::parse(next_arg(args, &mut i, "--preset")?)?);
            }
            "--category" => {
                category = Some(Category::parse(next_arg(args, &mut i, "--category")?)?);
            }
            "--filter" => {
                filter = Some(next_arg(args, &mut i, "--filter")?.to_string());
            }
            "--json" => json_mode = true,
            "--out" => {
                out_path = Some(PathBuf::from(next_arg(args, &mut i, "--out")?));
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown catalog option `{other}`")),
        }
        i += 1;
    }

    let gvisor_dir = gvisor_dir.ok_or("missing `--gvisor-dir <path>` (or set GVISOR_DIR)")?;
    let catalog = Catalog::from_gvisor_dir(&gvisor_dir, arch)?;
    let entries = catalog.filter_with_preset(tier, preset, category, filter.as_deref());

    let output = if json_mode {
        catalog.to_json(&entries).to_json_pretty()
    } else {
        catalog.format_table(&entries)
    };

    if let Some(path) = out_path {
        fs::write(&path, output).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    } else {
        write_stdout_ignore_broken_pipe(&output)?;
    }
    Ok(())
}

fn cmd_build(args: &[String]) -> Result<(), String> {
    let mut gvisor_dir: Option<PathBuf> = env::var_os("GVISOR_DIR").map(PathBuf::from);
    let mut arch = Arch::host()?;
    let mut out_dir: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut filter: Option<String> = None;
    let mut tier: Option<Tier> = None;
    let mut preset: Option<Preset> = None;
    let mut category: Option<Category> = None;
    let mut jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut force = false;
    let mut rebuild_deps = false;
    let mut cxx: Option<String> = None;
    let mut absl_src: Option<PathBuf> = None;
    let mut gtest_src: Option<PathBuf> = None;
    let mut report_json: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--gvisor-dir" => {
                gvisor_dir = Some(PathBuf::from(next_arg(args, &mut i, "--gvisor-dir")?));
            }
            "--out-dir" => {
                out_dir = Some(PathBuf::from(next_arg(args, &mut i, "--out-dir")?));
            }
            "--cache-dir" => {
                cache_dir = Some(PathBuf::from(next_arg(args, &mut i, "--cache-dir")?));
            }
            "--arch" => {
                arch = Arch::parse(next_arg(args, &mut i, "--arch")?)?;
            }
            "--filter" => {
                filter = Some(next_arg(args, &mut i, "--filter")?.to_string());
            }
            "--tier" => {
                let val = next_arg(args, &mut i, "--tier")?;
                parse_tier_or_preset_flag(val, &mut tier, &mut preset)?;
            }
            "--preset" => {
                preset = Some(Preset::parse(next_arg(args, &mut i, "--preset")?)?);
            }
            "--category" => {
                category = Some(Category::parse(next_arg(args, &mut i, "--category")?)?);
            }
            "--jobs" | "-j" => {
                let raw = next_arg(args, &mut i, "--jobs")?;
                jobs = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid `--jobs` value `{raw}`"))?;
            }
            "--force" => force = true,
            "--rebuild-deps" => rebuild_deps = true,
            "--cxx" => {
                cxx = Some(next_arg(args, &mut i, "--cxx")?.to_string());
            }
            "--absl-src" => {
                absl_src = Some(PathBuf::from(next_arg(args, &mut i, "--absl-src")?));
            }
            "--gtest-src" => {
                gtest_src = Some(PathBuf::from(next_arg(args, &mut i, "--gtest-src")?));
            }
            "--report-json" => {
                report_json = Some(PathBuf::from(next_arg(args, &mut i, "--report-json")?));
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown build option `{other}`")),
        }
        i += 1;
    }

    let gvisor_dir = gvisor_dir.ok_or("missing `--gvisor-dir <path>` (or set GVISOR_DIR)")?;
    let default_root = default_target_dir();
    let out_dir =
        out_dir.unwrap_or_else(|| default_root.join("conformance-bins").join(arch.as_str()));
    let cache_dir =
        cache_dir.unwrap_or_else(|| default_root.join("conformance-cache").join(arch.as_str()));

    let cfg = BuildConfig {
        gvisor_dir,
        out_dir,
        cache_dir,
        arch,
        filter,
        tier,
        preset,
        category,
        jobs,
        force,
        rebuild_deps,
        cxx,
        absl_src,
        gtest_src,
    };

    let report = build_suite(&cfg)?;
    let built = report.count_tests(BuildStatus::Built);
    let cached = report.count_tests(BuildStatus::Cached);
    let skipped = report.count_tests(BuildStatus::SkippedUnsupportedArch);
    let failed = report.count_tests(BuildStatus::Failed);
    let verified = report.static_verified_count();

    println!(
        "\nBuild summary (arch={}, compiler={}, out={}):\n\
         \x20 Tests built:           {}\n\
         \x20 Tests cached:          {}\n\
         \x20 Tests skipped (arch):  {}\n\
         \x20 Tests failed:          {}\n\
         \x20 Verified static ELF:   {} (zero PT_INTERP / zero PT_DYNAMIC)\n\
         \x20 Timings:               deps={} util={} libs={} targets={} total={}",
        report.arch,
        report.compiler,
        report.out_dir.display(),
        built,
        cached,
        skipped,
        failed,
        verified,
        format_duration_ms(report.deps_elapsed_ms),
        format_duration_ms(report.util_elapsed_ms),
        format_duration_ms(report.libs_elapsed_ms),
        format_duration_ms(report.targets_elapsed_ms),
        format_duration_ms(report.total_elapsed_ms),
    );

    if failed > 0 {
        println!("\nFailed targets:");
        for o in report
            .outcomes
            .iter()
            .filter(|o| o.status == BuildStatus::Failed)
        {
            let reason = o
                .error
                .as_deref()
                .unwrap_or("unknown error")
                .lines()
                .take(3)
                .collect::<Vec<_>>()
                .join(" | ");
            println!("  - {}: {}", o.name, reason);
        }
    }

    if let Some(rp) = report_json {
        fs::write(&rp, report.to_json().to_json_pretty())
            .map_err(|e| format!("write report {}: {e}", rp.display()))?;
    }

    if built + cached == 0 && failed > 0 {
        return Err(format!("all {failed} selected targets failed to build"));
    }
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let arch = Arch::host()?;
    let mut bins_dir = default_target_dir()
        .join("conformance-bins")
        .join(arch.as_str());
    let mut runner_name = "native".to_string();
    let mut compare_runners: Option<String> = None;
    let mut warden_bin: Option<PathBuf> = None;
    let mut warden_mode = WardenMode::Direct;
    let mut rvisor_platform: Option<String> = None;
    let mut rvisor_platforms: Option<String> = None;
    let mut busybox = default_target_dir()
        .join("fixtures")
        .join(format!("{}-linux-musl", arch.as_str()))
        .join("busybox");
    let mut busybox_flag = false;
    let mut runsc_bin = PathBuf::from("runsc");
    let mut runsc_platform: Option<String> = None;
    let mut jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut timeout_secs: u64 = 30;
    let mut filter: Option<String> = None;
    let mut tier: Option<Tier> = None;
    let mut preset: Option<Preset> = None;
    let mut category: Option<Category> = None;
    let mut gtest_filter: Option<String> = None;
    let mut matrix_md: Option<PathBuf> = None;
    let mut matrix_json: Option<PathBuf> = None;
    let mut compare_path: Option<PathBuf> = None;
    let mut fail_on_regression = false;
    let mut verify_static = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bins-dir" => {
                bins_dir = PathBuf::from(next_arg(args, &mut i, "--bins-dir")?);
            }
            "--runner" => {
                runner_name = next_arg(args, &mut i, "--runner")?.to_string();
            }
            "--compare-runners" => {
                compare_runners = Some(next_arg(args, &mut i, "--compare-runners")?.to_string());
            }
            "--warden-bin" => {
                warden_bin = Some(PathBuf::from(next_arg(args, &mut i, "--warden-bin")?));
            }
            "--warden-mode" => {
                warden_mode = WardenMode::parse(next_arg(args, &mut i, "--warden-mode")?)?;
            }
            "--rvisor-platform" => {
                rvisor_platform = Some(next_arg(args, &mut i, "--rvisor-platform")?.to_string());
            }
            "--rvisor-platforms" => {
                rvisor_platforms = Some(next_arg(args, &mut i, "--rvisor-platforms")?.to_string());
            }
            "--busybox" => {
                busybox = PathBuf::from(next_arg(args, &mut i, "--busybox")?);
                busybox_flag = true;
            }
            "--runsc-bin" => {
                runsc_bin = PathBuf::from(next_arg(args, &mut i, "--runsc-bin")?);
            }
            "--runsc-platform" => {
                runsc_platform = Some(next_arg(args, &mut i, "--runsc-platform")?.to_string());
            }
            "--jobs" | "-j" => {
                let raw = next_arg(args, &mut i, "--jobs")?;
                jobs = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid `--jobs` value `{raw}`"))?;
            }
            "--timeout" => {
                let raw = next_arg(args, &mut i, "--timeout")?;
                timeout_secs = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid `--timeout` value `{raw}`"))?;
            }
            "--filter" => {
                filter = Some(next_arg(args, &mut i, "--filter")?.to_string());
            }
            "--tier" => {
                let val = next_arg(args, &mut i, "--tier")?;
                parse_tier_or_preset_flag(val, &mut tier, &mut preset)?;
            }
            "--preset" => {
                preset = Some(Preset::parse(next_arg(args, &mut i, "--preset")?)?);
            }
            "--category" => {
                category = Some(Category::parse(next_arg(args, &mut i, "--category")?)?);
            }
            "--gtest-filter" => {
                gtest_filter = Some(next_arg(args, &mut i, "--gtest-filter")?.to_string());
            }
            "--matrix-md" => {
                matrix_md = Some(PathBuf::from(next_arg(args, &mut i, "--matrix-md")?));
            }
            "--matrix-json" => {
                matrix_json = Some(PathBuf::from(next_arg(args, &mut i, "--matrix-json")?));
            }
            "--compare" => {
                compare_path = Some(PathBuf::from(next_arg(args, &mut i, "--compare")?));
            }
            "--fail-on-regression" => fail_on_regression = true,
            "--no-verify-static" => verify_static = false,
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown run option `{other}`")),
        }
        i += 1;
    }

    let timeout = Duration::from_secs(timeout_secs.max(1));

    if rvisor_platform.is_some() && rvisor_platforms.is_some() {
        return Err("cannot specify both `--rvisor-platform` and `--rvisor-platforms`".into());
    }
    let wants_rvisor = match &compare_runners {
        Some(spec) => parse_runner_list(spec)?.iter().any(|r| r == "rvisor"),
        None => runner_name == "rvisor",
    };
    if let Some(p) = &rvisor_platform {
        if !wants_rvisor {
            return Err("`--rvisor-platform` only applies to the rvisor runner".into());
        }
        resolve_rvisor_platform(Some(p))?;
    }
    let parsed_rvisor_platforms: Option<Vec<String>> = if let Some(spec) = &rvisor_platforms {
        if !wants_rvisor {
            return Err("`--rvisor-platforms` only applies to the rvisor runner".into());
        }
        Some(parse_rvisor_platforms(spec)?)
    } else {
        None
    };
    if busybox_flag {
        if !wants_rvisor || warden_mode != WardenMode::Direct {
            return Err("`--busybox` only applies to the rvisor runner in direct mode".into());
        }
        if !busybox.is_file() {
            return Err(format!("`--busybox`: no file at {}", busybox.display()));
        }
    }

    if compare_runners.is_none()
        && let Some(plats) = &parsed_rvisor_platforms
    {
        if plats.len() > 1 {
            compare_runners = Some("rvisor".to_string());
        } else if let Some(single) = plats.first() {
            rvisor_platform = Some(single.clone());
        }
    }

    if let Some(spec) = compare_runners {
        let wanted = parse_runner_list(&spec)?;
        let run_one_col =
            |name: &str, runner_opt: Result<RunnerKind, String>| -> Result<RunnerColumn, String> {
                if !wanted.iter().any(|w| w == name) {
                    return Ok(RunnerColumn::unavailable("not requested"));
                }
                let runner = match runner_opt {
                    Ok(r) => r,
                    Err(reason) => return Ok(RunnerColumn::unavailable(reason)),
                };
                if let Err(reason) = validate_runner(&runner) {
                    return Ok(RunnerColumn::unavailable(reason));
                }
                let cfg = RunConfig {
                    bins_dir: bins_dir.clone(),
                    runner: runner.clone(),
                    jobs,
                    timeout,
                    filter: filter.clone(),
                    tier,
                    preset,
                    category,
                    gtest_filter: gtest_filter.clone(),
                    verify_static,
                    extra_args: Vec::new(),
                };
                let (results, wall_ms) = run_suite(&cfg)?;
                let host = HostMetadata::detect_with_details(
                    runner.name(),
                    runner.detect_version(),
                    runner.platform_label(),
                );
                Ok(RunnerColumn::Measured(Box::new(PassMatrix::new(
                    host, wall_ms, results,
                ))))
            };

        let native_col = run_one_col("native", Ok(RunnerKind::Native))?;
        let runsc_col = run_one_col(
            "runsc",
            Ok(RunnerKind::Runsc {
                runsc_bin: runsc_bin.clone(),
                platform: runsc_platform.clone(),
            }),
        )?;

        let make_rvisor_runner = |plat: Option<String>| -> Result<RunnerKind, String> {
            warden_bin.clone().map_or_else(
                || Err("rvisor-warden not supplied (`--warden-bin` omitted)".into()),
                |wb| {
                    Ok(RunnerKind::Rvisor {
                        warden_bin: wb,
                        mode: warden_mode,
                        platform: plat,
                        busybox: Some(busybox.clone()),
                    })
                },
            )
        };

        let cmp = match parsed_rvisor_platforms {
            Some(plats) if plats.len() > 1 => {
                let mut rvisor_cols = Vec::with_capacity(plats.len());
                for plat in plats {
                    let col = run_one_col("rvisor", make_rvisor_runner(Some(plat.clone())))?;
                    rvisor_cols.push(RvisorPlatformColumn {
                        platform: plat,
                        column: col,
                    });
                }
                ComparisonMatrix::new_multi_platform(native_col, runsc_col, rvisor_cols)
            }
            other => {
                let single_plat = other.and_then(|mut p| p.pop()).or(rvisor_platform);
                let rvisor_col = run_one_col("rvisor", make_rvisor_runner(single_plat))?;
                ComparisonMatrix::new(native_col, runsc_col, rvisor_col)
            }
        };

        println!("\n{}", cmp.format_text_summary());

        let kind_label = if cmp.is_multi_platform() {
            "multi-platform"
        } else {
            "3-column"
        };
        if let Some(json_path) = &matrix_json {
            cmp.save_json(json_path)?;
            println!(
                "  Wrote {kind_label} JSON comparison to {}",
                json_path.display()
            );
        }
        if let Some(md_path) = &matrix_md {
            cmp.save_markdown(md_path)?;
            println!(
                "  Wrote {kind_label} Markdown comparison to {}",
                md_path.display()
            );
        }

        if let Some(base_path) = &compare_path {
            let baseline = LoadedMatrix::load_json(base_path)?;
            let current = LoadedMatrix::Comparison(Box::new(cmp));
            let diff = ComparisonDiff::compare(&baseline, &current)?;
            println!("\n{}", diff.format_text());
            if fail_on_regression && diff.has_regressions() {
                return Err("conformance regression detected against baseline".into());
            }
        }
        return Ok(());
    }

    let runner = match runner_name.as_str() {
        "native" => RunnerKind::Native,
        "rvisor" => {
            let wb = warden_bin.ok_or(
                "`--runner rvisor` requires `--warden-bin <path>` pointing to `rvisor-warden`",
            )?;
            RunnerKind::Rvisor {
                warden_bin: wb,
                mode: warden_mode,
                platform: rvisor_platform,
                busybox: Some(busybox),
            }
        }
        "runsc" => RunnerKind::Runsc {
            runsc_bin,
            platform: runsc_platform,
        },
        other => {
            return Err(format!(
                "unknown runner `{other}` (expected `native`, `rvisor`, or `runsc`)"
            ));
        }
    };

    let cfg = RunConfig {
        bins_dir,
        runner: runner.clone(),
        jobs,
        timeout,
        filter,
        tier,
        preset,
        category,
        gtest_filter,
        verify_static,
        extra_args: Vec::new(),
    };

    let (results, wall_ms) = run_suite(&cfg)?;
    let host = HostMetadata::detect_with_details(
        runner.name(),
        runner.detect_version(),
        runner.platform_label(),
    );
    let matrix = PassMatrix::new(host, wall_ms, results);

    let s = &matrix.summary;
    println!(
        "\nConformance run summary (runner={}, binary_version={}, wall={}):\n\
         \x20 Binaries: {} total | {} passed | {} failed | {} skipped | {} crashed | {} timed_out | {} error\n\
         \x20 Subtests: {} total | {} passed | {} failed | {} skipped | {} crashed | {} not_run",
        matrix.host.runner,
        matrix.binary_version,
        format_duration_ms(matrix.wall_elapsed_ms),
        s.binaries_total,
        s.binaries_passed,
        s.binaries_failed,
        s.binaries_skipped,
        s.binaries_crashed,
        s.binaries_timed_out,
        s.binaries_error,
        s.subtests_total,
        s.subtests_passed,
        s.subtests_failed,
        s.subtests_skipped,
        s.subtests_crashed,
        s.subtests_not_run
    );

    if let Some(json_path) = &matrix_json {
        matrix.save_json(json_path)?;
        println!("  Wrote JSON pass matrix to {}", json_path.display());
    }
    if let Some(md_path) = &matrix_md {
        matrix.save_markdown(md_path)?;
        println!("  Wrote Markdown pass matrix to {}", md_path.display());
    }

    if let Some(base_path) = &compare_path {
        let baseline = LoadedMatrix::load_json(base_path)?;
        let current = LoadedMatrix::Single(Box::new(matrix));
        let diff = ComparisonDiff::compare(&baseline, &current)?;
        println!("\n{}", diff.format_text());
        if fail_on_regression && diff.has_regressions() {
            return Err("conformance regression detected against baseline".into());
        }
    }

    Ok(())
}

fn parse_runner_list(spec: &str) -> Result<Vec<String>, String> {
    if spec == "all" {
        return Ok(vec!["native".into(), "runsc".into(), "rvisor".into()]);
    }
    let mut out = Vec::new();
    for raw in spec.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        match name {
            "native" | "runsc" | "rvisor" => {
                if !out.iter().any(|x| x == name) {
                    out.push(name.to_string());
                }
            }
            other => {
                return Err(format!(
                    "unknown runner `{other}` in `--compare-runners` (expected `native`, `runsc`, `rvisor`, or `all`)"
                ));
            }
        }
    }
    if out.is_empty() {
        return Err("`--compare-runners` requires at least one runner".into());
    }
    Ok(out)
}

fn cmd_compare(args: &[String]) -> Result<(), String> {
    let mut native_path: Option<PathBuf> = None;
    let mut runsc_path: Option<PathBuf> = None;
    let mut rvisor_path: Option<PathBuf> = None;
    let mut native_reason = "not measured".to_string();
    let mut runsc_reason = "not measured".to_string();
    let mut rvisor_reason = "not measured".to_string();
    let mut out_md: Option<PathBuf> = None;
    let mut out_json: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--native" => {
                native_path = Some(PathBuf::from(next_arg(args, &mut i, "--native")?));
            }
            "--runsc" => {
                runsc_path = Some(PathBuf::from(next_arg(args, &mut i, "--runsc")?));
            }
            "--rvisor" => {
                rvisor_path = Some(PathBuf::from(next_arg(args, &mut i, "--rvisor")?));
            }
            "--native-reason" => {
                native_reason = next_arg(args, &mut i, "--native-reason")?.to_string();
            }
            "--runsc-reason" => {
                runsc_reason = next_arg(args, &mut i, "--runsc-reason")?.to_string();
            }
            "--rvisor-reason" => {
                rvisor_reason = next_arg(args, &mut i, "--rvisor-reason")?.to_string();
            }
            "--out-md" => {
                out_md = Some(PathBuf::from(next_arg(args, &mut i, "--out-md")?));
            }
            "--out-json" => {
                out_json = Some(PathBuf::from(next_arg(args, &mut i, "--out-json")?));
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown compare option `{other}`")),
        }
        i += 1;
    }

    if native_path.is_none() && runsc_path.is_none() && rvisor_path.is_none() {
        return Err(
            "usage: rvisor-conformance compare [--native <json>] [--runsc <json>] [--rvisor <json>] [--out-md <path>] [--out-json <path>]"
                .into(),
        );
    }

    let load_col = |path: Option<PathBuf>, reason: String| -> Result<RunnerColumn, String> {
        match path {
            Some(p) => Ok(RunnerColumn::Measured(Box::new(PassMatrix::load_json(&p)?))),
            None => Ok(RunnerColumn::unavailable(reason)),
        }
    };

    let cmp = ComparisonMatrix::new(
        load_col(native_path, native_reason)?,
        load_col(runsc_path, runsc_reason)?,
        load_col(rvisor_path, rvisor_reason)?,
    );

    if let Some(json_path) = &out_json {
        cmp.save_json(json_path)?;
    }
    if let Some(md_path) = &out_md {
        cmp.save_markdown(md_path)?;
    } else {
        write_stdout_ignore_broken_pipe(&cmp.to_markdown())?;
    }
    Ok(())
}

fn cmd_diff(args: &[String]) -> Result<(), String> {
    let mut paths = Vec::new();
    let mut fail_on_regression = false;
    for arg in args {
        match arg.as_str() {
            "--fail-on-regression" => fail_on_regression = true,
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    if paths.len() != 2 {
        return Err(
            "usage: rvisor-conformance diff <baseline.json> <current.json> [--fail-on-regression]"
                .into(),
        );
    }
    let baseline = LoadedMatrix::load_json(&paths[0])?;
    let current = LoadedMatrix::load_json(&paths[1])?;
    let diff = ComparisonDiff::compare(&baseline, &current)?;
    print!("{}", diff.format_text());
    if fail_on_regression && diff.has_regressions() {
        return Err("conformance regression detected against baseline".into());
    }
    Ok(())
}

fn cmd_triage(args: &[String]) -> Result<(), String> {
    let mut cfg = TriageConfig {
        bins_dir: default_target_dir()
            .join("conformance-bins")
            .join(Arch::host()?.as_str()),
        tier: None,
        preset: None,
        category: None,
        filter: None,
        jobs: 16,
        timeout: Duration::from_secs(25),
        rvisor_json: None,
        top: 25,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bins-dir" => cfg.bins_dir = PathBuf::from(next_arg(args, &mut i, "--bins-dir")?),
            "--rvisor-json" => {
                cfg.rvisor_json = Some(PathBuf::from(next_arg(args, &mut i, "--rvisor-json")?));
            }
            "--jobs" | "-j" => cfg.jobs = parse_num(next_arg(args, &mut i, "--jobs")?, "--jobs")?,
            "--timeout" => {
                let secs: u64 = parse_num(next_arg(args, &mut i, "--timeout")?, "--timeout")?;
                cfg.timeout = Duration::from_secs(secs.max(1));
            }
            "--top" => cfg.top = parse_num(next_arg(args, &mut i, "--top")?, "--top")?,
            "--tier" => {
                let val = next_arg(args, &mut i, "--tier")?;
                parse_tier_or_preset_flag(val, &mut cfg.tier, &mut cfg.preset)?;
            }
            "--preset" => cfg.preset = Some(Preset::parse(next_arg(args, &mut i, "--preset")?)?),
            "--category" => {
                cfg.category = Some(Category::parse(next_arg(args, &mut i, "--category")?)?);
            }
            "--filter" => cfg.filter = Some(next_arg(args, &mut i, "--filter")?.to_string()),
            other => return Err(format!("unknown triage option `{other}`")),
        }
        i += 1;
    }
    write_stdout_ignore_broken_pipe(&run_triage(&cfg)?)
}

fn parse_num<T: std::str::FromStr>(raw: &str, flag: &str) -> Result<T, String> {
    raw.parse()
        .map_err(|_| format!("invalid `{flag}` value `{raw}`"))
}

fn cmd_verify(args: &[String]) -> Result<(), String> {
    let mut target: Option<PathBuf> = None;
    let mut arch: Option<Arch> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--arch" => {
                arch = Some(Arch::parse(next_arg(args, &mut i, "--arch")?)?);
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other if target.is_none() => target = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected verify argument `{other}`")),
        }
        i += 1;
    }
    let target =
        target.ok_or("usage: rvisor-conformance verify <binary-or-dir> [--arch x86_64|aarch64]")?;

    let mut files = Vec::new();
    if target.is_file() {
        files.push(target);
    } else if target.is_dir() {
        for entry in fs::read_dir(&target)
            .map_err(|e| format!("failed to read {}: {e}", target.display()))?
            .flatten()
        {
            let p = entry.path();
            if p.is_file()
                && p.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
                    !n.starts_with('.') && !n.ends_with(".json") && !n.ends_with(".md")
                })
            {
                files.push(p);
            }
        }
        files.sort();
    } else {
        return Err(format!("path does not exist: {}", target.display()));
    }

    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    for path in &files {
        match verify_static_elf(path, arch) {
            Ok(info) => {
                ok_count += 1;
                if files.len() <= 20 {
                    println!(
                        "OK   {} (machine={}, phnum={}, PT_LOAD={}, PT_INTERP=false, PT_DYNAMIC=false)",
                        path.display(),
                        info.machine,
                        info.phnum,
                        info.load_segments
                    );
                }
            }
            Err(e) => {
                fail_count += 1;
                eprintln!("FAIL {e}");
            }
        }
    }
    println!(
        "Verified {ok_count}/{} binaries as fully static ELF (zero PT_INTERP, zero PT_DYNAMIC).",
        files.len()
    );
    if fail_count > 0 {
        return Err(format!(
            "{fail_count} binary(ies) failed static ELF verification"
        ));
    }
    Ok(())
}

fn next_arg<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> Result<&'a str, String> {
    *idx += 1;
    args.get(*idx)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn write_stdout_ignore_broken_pipe(text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(format!("stdout write failed: {e}")),
    }
}

fn default_target_dir() -> PathBuf {
    if let Ok(dir) = env::var("CARGO_TARGET_DIR") {
        return PathBuf::from(dir);
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(ws) = manifest.parent().and_then(Path::parent) {
        return ws.join("target");
    }
    PathBuf::from("target")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tier_or_preset_accepts_tier3_aliases() {
        for alias in ["tier3", "tier-3", "net-sockets", "tier3:net-sockets"] {
            let mut tier = None;
            let mut preset = None;
            parse_tier_or_preset_flag(alias, &mut tier, &mut preset).unwrap();
            assert_eq!(tier, None);
            assert_eq!(preset, Some(Preset::NetSockets));
        }

        let mut tier = None;
        let mut preset = None;
        let err = parse_tier_or_preset_flag("bogus", &mut tier, &mut preset).unwrap_err();
        assert!(err.contains("tier3"));
        assert!(err.contains("net-sockets"));
    }
}
