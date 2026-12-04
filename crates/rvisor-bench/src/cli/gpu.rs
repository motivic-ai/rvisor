use std::env;
use std::path::PathBuf;
use std::process;
use std::time::Duration;

use rvisor_bench::gpu_parity::RestoreFault;
use rvisor_bench::{
    GpuBenchConfig, GpuParityConfig, GpuScoreboardReport, GpuSnapshotConfig, GpuSnapshotReport,
    GpuWorkload, compare_gpu_reports, compare_gpu_snapshot_reports, run_gpu_parity_scoreboard,
    run_gpu_scoreboard, run_gpu_snapshot_scoreboard,
};

use super::usage::{GPU_PARITY_USAGE, print_gpu_snapshot_usage, print_gpu_usage};
use super::{reject_inline_val, split_long_flag, take_flag_val};

#[derive(Debug, PartialEq)]
pub(super) enum GpuCliAction {
    Help,
    Run {
        config: Box<GpuBenchConfig>,
        json: bool,
        save: Option<PathBuf>,
        compare: Option<PathBuf>,
    },
}

pub(super) fn parse_gpu_args(
    args: &[String],
    torch_env: Option<PathBuf>,
) -> Result<GpuCliAction, String> {
    let mut cfg = GpuBenchConfig::default();
    let mut json = false;
    let mut save: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut i = 1;

    while i < args.len() {
        let raw_arg = args[i].as_str();
        let (flag, inline) = split_long_flag(raw_arg);
        let mut val = || take_flag_val(args, &mut i, flag, inline);
        let set_flag = |slot: &mut bool| {
            reject_inline_val(flag, inline)?;
            *slot = true;
            Ok::<(), String>(())
        };
        match flag {
            "-h" | "--help" => {
                reject_inline_val(flag, inline)?;
                return Ok(GpuCliAction::Help);
            }
            "--iters" => {
                let raw = val()?;
                cfg.iters = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --iters `{raw}`: {e}"))?;
            }
            "--warmup" => {
                let raw = val()?;
                cfg.warmup = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --warmup `{raw}`: {e}"))?;
            }
            "--workloads" => {
                let raw = val()?;
                let mut list = Vec::new();
                for tok in raw.split(',') {
                    let tok = tok.trim();
                    if tok.is_empty() {
                        return Err(format!("invalid --workloads `{raw}`: empty element"));
                    }
                    let w = GpuWorkload::parse(tok)?;
                    if !list.contains(&w) {
                        list.push(w);
                    }
                }
                if list.is_empty() {
                    return Err("--workloads requires at least one workload".to_owned());
                }
                cfg.workloads = list;
            }
            "--runsc-bin" => cfg.runsc_bin = Some(val()?.into()),
            "--runsc-platform" => cfg.runsc_platform = val()?,
            "--skip-runsc" => set_flag(&mut cfg.skip_runsc)?,
            "--warden-bin" => cfg.warden_bin = Some(val()?.into()),
            "--broker-bin" => cfg.broker_bin = Some(val()?.into()),
            "--rvisor-platform" | "--platform" => cfg.rvisor_platform = val()?,
            "--image" => cfg.image = Some(val()?),
            "--blob-dir" => cfg.blob_dir = Some(val()?.into()),
            "--rootfs" => cfg.rootfs = Some(val()?.into()),
            "--driver-layer" | "--nvidia-driver-layer" => cfg.driver_layer = Some(val()?.into()),
            "--guest-uuid" => {
                let raw = val()?;
                cfg.guest_uuid = (!raw.eq_ignore_ascii_case("none")).then_some(raw);
            }
            "--guest-pci" => {
                let raw = val()?;
                cfg.guest_pci =
                    (!raw.eq_ignore_ascii_case("none") && !raw.is_empty()).then_some(raw);
            }
            "--torch-python" => cfg.torch_python = Some(val()?.into()),
            "--cold" => set_flag(&mut cfg.cold)?,
            "--require-gpu" => set_flag(&mut cfg.require_gpu)?,
            "--self-test" => set_flag(&mut cfg.self_test)?,
            "--json" => set_flag(&mut json)?,
            "--save" => save = Some(val()?.into()),
            "--compare" => compare = Some(val()?.into()),
            _ => return Err(format!("unknown `gpu` option: {raw_arg}")),
        }
        i += 1;
    }

    if cfg.torch_python.is_none() {
        cfg.torch_python = torch_env;
    }
    cfg.validate()?;

    Ok(GpuCliAction::Run {
        config: Box::new(cfg),
        json,
        save,
        compare,
    })
}

pub(crate) fn cmd_gpu(args: &[String]) {
    let torch_env = env::var_os("TORCH_PYTHON")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let (cfg, json, save, compare) = match parse_gpu_args(args, torch_env) {
        Ok(GpuCliAction::Help) => {
            print_gpu_usage();
            return;
        }
        Ok(GpuCliAction::Run {
            config,
            json,
            save,
            compare,
        }) => (config, json, save, compare),
        Err(e) => {
            eprintln!("error: {e}");
            print_gpu_usage();
            process::exit(2);
        }
    };

    let report = match run_gpu_scoreboard(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench gpu error: {e}");
            process::exit(1);
        }
    };

    if let Some(ref path) = save
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving gpu report: {e}");
        process::exit(1);
    }

    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.render_table());
    }

    if let Some(ref path) = compare {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading gpu baseline `{}`: {e}", path.display());
                process::exit(1);
            }
        };
        let baseline = match GpuScoreboardReport::from_json(&raw) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("error parsing gpu baseline `{}`: {e}", path.display());
                process::exit(1);
            }
        };
        let diff = compare_gpu_reports(&report, &baseline);
        if json {
            eprint!("\n{diff}");
        } else {
            print!("\n{diff}");
        }
    }

    if !report.all_measured_passed {
        process::exit(1);
    }
}

pub(super) fn parse_gpu_parity_args(
    args: &[String],
) -> Result<Option<(GpuParityConfig, Option<PathBuf>)>, String> {
    let mut cfg = GpuParityConfig::default();
    let mut fault_after = None;
    let mut json = None;
    let mut it = args.iter().skip(1);
    while let Some(raw) = it.next() {
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) => (f, Some(v.to_owned())),
            None => (raw.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next().cloned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--vram-sizes" => cfg.vram_sizes = GpuSnapshotConfig::parse_vram_sizes(&value()?)?,
            "--runs" => {
                cfg.runs = value()?
                    .parse()
                    .map_err(|_| "--runs requires a positive integer".to_owned())?;
            }
            "--columns" => cfg.columns = value()?.split(',').map(str::to_owned).collect(),
            "--restore-fault" => cfg.restore_fault = Some(RestoreFault::parse(&value()?)?),
            "--restore-fault-after" | "--restore-fault-reply-within" => {
                let seconds = value()?
                    .parse()
                    .map_err(|_| format!("{flag} requires a positive integer in seconds"))?;
                let duration = Some(Duration::from_secs(seconds));
                if flag == "--restore-fault-after" {
                    fault_after = duration;
                } else {
                    cfg.restore_fault_reply_within = duration;
                }
            }
            "--warden" => cfg.warden = Some(PathBuf::from(value()?)),
            "--gpuio-broker" => cfg.gpuio_broker = Some(PathBuf::from(value()?)),
            "--cuda-checkpoint" => cfg.cuda_checkpoint = Some(PathBuf::from(value()?)),
            "--runsc" => cfg.runsc = Some(PathBuf::from(value()?)),
            "--json" => json = Some(PathBuf::from(value()?)),
            "--keep-cache" if inline.is_none() => cfg.drop_cache = false,
            "--clone" if inline.is_none() => cfg.clone_live = true,
            _ => return Err(format!("unknown `gpu-parity` option: {raw}")),
        }
    }
    if let Some(delay) = fault_after {
        if cfg.restore_fault.is_none() {
            return Err("--restore-fault-after requires --restore-fault".to_owned());
        }
        cfg.restore_fault_after = delay;
    }
    cfg.validate()?;
    Ok(Some((cfg, json)))
}

pub(crate) fn cmd_gpu_parity(args: &[String]) {
    let (cfg, json) = match parse_gpu_parity_args(args) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            eprintln!("{GPU_PARITY_USAGE}");
            return;
        }
        Err(e) => {
            eprintln!("error: {e}\n{GPU_PARITY_USAGE}");
            process::exit(2);
        }
    };
    let report = match run_gpu_parity_scoreboard(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench gpu-parity error: {e}");
            process::exit(1);
        }
    };
    if let Some(path) = json
        && let Err(e) = report.save_json(&path)
    {
        eprintln!("error saving gpu-parity report: {e}");
        process::exit(1);
    }
    print!("{}", report.render_table());
    if !report.passed() {
        process::exit(1);
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum GpuSnapshotCliAction {
    Help,
    Run {
        config: Box<GpuSnapshotConfig>,
        json_stdout: bool,
        json_path: Option<PathBuf>,
        compare: Option<PathBuf>,
    },
}

pub(super) fn parse_gpu_snapshot_args(args: &[String]) -> Result<GpuSnapshotCliAction, String> {
    let mut cfg = GpuSnapshotConfig::default();
    let mut json_stdout = false;
    let mut json_path: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut i = 1;

    while i < args.len() {
        let raw_arg = args[i].as_str();
        let (flag, inline) = split_long_flag(raw_arg);
        let mut val = || take_flag_val(args, &mut i, flag, inline);
        let set_flag = |slot: &mut bool, v: bool| {
            reject_inline_val(flag, inline)?;
            *slot = v;
            Ok::<(), String>(())
        };
        match flag {
            "-h" | "--help" => {
                reject_inline_val(flag, inline)?;
                return Ok(GpuSnapshotCliAction::Help);
            }
            "--vram-sizes" => cfg.vram_sizes = GpuSnapshotConfig::parse_vram_sizes(&val()?)?,
            "--runs" => {
                let raw = val()?;
                cfg.runs = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --runs `{raw}`: {e}"))?;
            }
            "--warden" | "--warden-bin" => cfg.warden = Some(val()?.into()),
            "--gpuio-broker" | "--broker-bin" => cfg.gpuio_broker = Some(val()?.into()),
            "--cuda-probe" => cfg.cuda_probe = Some(val()?.into()),
            "--uvm-probe" => cfg.uvm_probe = Some(val()?.into()),
            "--gpu-uuids" => {
                let raw = val()?;
                let uuids: Vec<String> = raw
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if uuids.is_empty() {
                    return Err("--gpu-uuids requires at least one UUID".to_owned());
                }
                cfg.gpu_uuids = uuids;
            }
            "--json" => {
                if let Some(v) = inline {
                    if v.is_empty() {
                        return Err("--json requires a non-empty path".to_owned());
                    }
                    json_path = Some(PathBuf::from(v));
                } else if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    if next.is_empty() {
                        return Err("--json requires a non-empty path".to_owned());
                    }
                    i += 1;
                    json_path = Some(PathBuf::from(next));
                } else {
                    json_stdout = true;
                }
            }
            "--save" => json_path = Some(val()?.into()),
            "--compare" => compare = Some(val()?.into()),
            "--max-regression-pct" => {
                let raw = val()?;
                cfg.max_regression_pct = raw
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --max-regression-pct `{raw}`: {e}"))?;
            }
            "--allow-unavailable" => set_flag(&mut cfg.allow_unavailable, true)?,
            "--require-native" => set_flag(&mut cfg.allow_unavailable, false)?,
            "--self-test" => set_flag(&mut cfg.self_test, true)?,
            _ => return Err(format!("unknown `gpu-snapshot` option: {raw_arg}")),
        }
        i += 1;
    }

    cfg.validate()?;
    Ok(GpuSnapshotCliAction::Run {
        config: Box::new(cfg),
        json_stdout,
        json_path,
        compare,
    })
}

pub(crate) fn cmd_gpu_snapshot(args: &[String]) {
    let (cfg, json_stdout, json_path, compare) = match parse_gpu_snapshot_args(args) {
        Ok(GpuSnapshotCliAction::Help) => {
            print_gpu_snapshot_usage();
            return;
        }
        Ok(GpuSnapshotCliAction::Run {
            config,
            json_stdout,
            json_path,
            compare,
        }) => (config, json_stdout, json_path, compare),
        Err(e) => {
            eprintln!("error: {e}");
            print_gpu_snapshot_usage();
            process::exit(2);
        }
    };

    let report = match run_gpu_snapshot_scoreboard(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench gpu-snapshot error: {e}");
            process::exit(1);
        }
    };

    if let Some(ref path) = json_path
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving gpu-snapshot report: {e}");
        process::exit(1);
    }

    if json_stdout {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.render_table());
    }

    let mut compare_passed = true;
    if let Some(ref path) = compare {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "error reading gpu-snapshot baseline `{}`: {e}",
                    path.display()
                );
                process::exit(1);
            }
        };
        let baseline = match GpuSnapshotReport::from_json(&raw) {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "error parsing gpu-snapshot baseline `{}`: {e} (a baseline in an older format has to be recorded again with --save)",
                    path.display()
                );
                process::exit(1);
            }
        };
        let cmp = compare_gpu_snapshot_reports(&report, &baseline, cfg.max_regression_pct);
        if json_stdout {
            eprint!("\n{}", cmp.summary);
        } else {
            print!("\n{}", cmp.summary);
        }
        if !cmp.passed() {
            eprintln!(
                "gpu-snapshot baseline regression detected: {}",
                cmp.regressions.join("; ")
            );
            compare_passed = false;
        }
    }

    let (exit_code, messages) = evaluate_gpu_snapshot_exit_code(&report, &cfg, compare_passed);
    for msg in messages {
        eprintln!("{msg}");
    }
    if exit_code != 0 {
        process::exit(exit_code);
    }
}

pub(super) fn evaluate_gpu_snapshot_exit_code(
    report: &GpuSnapshotReport,
    cfg: &GpuSnapshotConfig,
    compare_passed: bool,
) -> (i32, Vec<String>) {
    let mut exit_code = if compare_passed { 0 } else { 1 };
    let mut messages = Vec::new();

    if let Err(errs) = report.validate_invariants() {
        messages.push(format!(
            "gpu-snapshot invariant check failed: {}",
            errs.join("; ")
        ));
        exit_code = 1;
    }

    if !cfg.self_test && !cfg.allow_unavailable && report.has_unavailable() {
        messages.push(
            "gpu-snapshot native prerequisites unavailable (pass --allow-unavailable for truthful N/A report or --self-test for offline verification)".to_owned(),
        );
        exit_code = 1;
    }

    (exit_code, messages)
}
