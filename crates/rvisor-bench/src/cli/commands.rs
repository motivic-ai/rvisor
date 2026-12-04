use std::path::PathBuf;
use std::process;
use std::time::Duration;

use rvisor_bench::null_worker::run_null_worker_with_shutdown;
use rvisor_bench::workloads::{WorkloadBenchConfig, run_workloads};
use rvisor_bench::{
    ChatterBody, ChatterConfig, CreateBenchConfig, CutoverBenchConfig, DrainConfig,
    DrainWorkerKind, JoinReport, JoinTarget, LoadgenConfig, LoadgenTier, NullWorkerConfig,
    RuntimeBenchConfig, SnapshotBenchConfig, parse_byte_size, run_chatter, run_create_scoreboard,
    run_cutover_benchmark, run_drain_scoreboard, run_loadgen, run_runtime_scoreboard,
    run_snapshot_scoreboard,
};

use super::usage::{
    print_chatter_usage, print_create_usage, print_cutover_usage, print_drain_usage,
    print_join_usage, print_loadgen_usage, print_null_worker_usage, print_runtime_usage,
    print_snapshot_usage, print_workloads_usage,
};
use super::{next_arg, parse_u32, parse_u64, parse_usize};

pub(crate) fn cmd_join(args: &[String]) {
    let mut target = JoinTarget::Local;
    let mut live = false;
    let mut json = false;
    let mut save: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_join_usage();
                return;
            }
            "--json" => json = true,
            "--live" => live = true,
            "--local" => target = JoinTarget::Local,
            "--ssh" => {
                let host = next_arg(args, &mut i, "--ssh");
                target = JoinTarget::Ssh(host.to_owned());
            }
            "--save" => save = Some(PathBuf::from(next_arg(args, &mut i, "--save"))),
            "--compare" => compare = Some(PathBuf::from(next_arg(args, &mut i, "--compare"))),
            other => {
                eprintln!("error: unknown `join` option: {other}");
                print_join_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    let report = if live {
        if !matches!(target, JoinTarget::Local) {
            eprintln!("error: `join --live` only supports `--local` (cannot combine with `--ssh`)");
            process::exit(2);
        }
        match JoinReport::measure_local_null_worker() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rvisor-bench join --live error: {e}");
                process::exit(1);
            }
        }
    } else {
        JoinReport::unimplemented_skeleton(target)
    };

    if let Some(ref path) = save
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving join report: {e}");
        process::exit(1);
    }

    if json {
        println!("{}", report.format_json());
    } else {
        print!("{}", report.format_table());
    }
    if let Some(ref path) = compare {
        match report.compare_baseline_file(path) {
            Ok(diff) => {
                if json {
                    eprint!("\n{diff}");
                } else {
                    print!("\n{diff}");
                }
            }
            Err(e) => {
                eprintln!("error comparing join baseline: {e}");
                process::exit(1);
            }
        }
    }
}

pub(crate) fn cmd_drain(args: &[String]) {
    let mut cfg = DrainConfig::default();
    let mut jobs_explicit = false;
    let mut worker_explicit = false;
    let mut with_gpu = false;
    let mut json = false;
    let mut save: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_drain_usage();
                return;
            }
            "--sim" => cfg.sim = true,
            "--live" => cfg.live = true,
            "--worker" => {
                let raw = next_arg(args, &mut i, "--worker");
                cfg.worker = DrainWorkerKind::parse(raw).unwrap_or_else(|e| {
                    eprintln!("error: {e}");
                    process::exit(2);
                });
                worker_explicit = true;
            }
            "--jobs" => {
                cfg.jobs = parse_usize(next_arg(args, &mut i, "--jobs"), "--jobs");
                jobs_explicit = true;
            }
            "--gpu-checkpointable-jobs" => {
                cfg.gpu_checkpointable_jobs = parse_usize(
                    next_arg(args, &mut i, "--gpu-checkpointable-jobs"),
                    "--gpu-checkpointable-jobs",
                );
            }
            "--gpu-non-checkpointable-jobs" => {
                cfg.gpu_non_checkpointable_jobs = parse_usize(
                    next_arg(args, &mut i, "--gpu-non-checkpointable-jobs"),
                    "--gpu-non-checkpointable-jobs",
                );
            }
            "--gpu-vram-mib" => {
                cfg.gpu_vram_mib =
                    parse_u64(next_arg(args, &mut i, "--gpu-vram-mib"), "--gpu-vram-mib");
            }
            "--gpu-checkpoint-bw-mib-s" => {
                cfg.gpu_checkpoint_bw_mib_s = parse_u64(
                    next_arg(args, &mut i, "--gpu-checkpoint-bw-mib-s"),
                    "--gpu-checkpoint-bw-mib-s",
                );
            }
            "--with-gpu" => with_gpu = true,
            "--notice-ms" => {
                cfg.notice_window_ms =
                    parse_u64(next_arg(args, &mut i, "--notice-ms"), "--notice-ms");
            }
            "--grace-ms" => {
                cfg.grace_ms = parse_u32(next_arg(args, &mut i, "--grace-ms"), "--grace-ms");
            }
            "--bin-dir" => {
                cfg.bin_dir = Some(PathBuf::from(next_arg(args, &mut i, "--bin-dir")));
            }
            "--platform" => {
                cfg.platform = next_arg(args, &mut i, "--platform").to_owned();
            }
            "--json" => json = true,
            "--save" => save = Some(PathBuf::from(next_arg(args, &mut i, "--save"))),
            "--compare" => compare = Some(PathBuf::from(next_arg(args, &mut i, "--compare"))),
            other => {
                eprintln!("error: unknown `drain` option: {other}");
                print_drain_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    if with_gpu && cfg.gpu_checkpointable_jobs == 0 && cfg.gpu_non_checkpointable_jobs == 0 {
        cfg.gpu_checkpointable_jobs = 2;
        cfg.gpu_non_checkpointable_jobs = 2;
    }

    if cfg.sim && worker_explicit {
        eprintln!("error: cannot combine `--sim` with `--worker`");
        process::exit(2);
    }
    if cfg.live && cfg.worker == DrainWorkerKind::Real && !jobs_explicit {
        cfg.jobs = rvisor_bench::drain::DEFAULT_LIVE_REAL_JOBS;
    }

    let report = match run_drain_scoreboard(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench drain error: {e}");
            process::exit(2);
        }
    };

    if let Some(ref path) = save
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving drain report: {e}");
        process::exit(1);
    }

    if json {
        println!("{}", report.format_json());
    } else {
        print!("{}", report.format_table());
    }
    if let Some(ref path) = compare {
        match report.compare_baseline_file(path) {
            Ok(diff) => {
                if json {
                    eprint!("\n{diff}");
                } else {
                    print!("\n{diff}");
                }
            }
            Err(e) => {
                eprintln!("error comparing drain baseline: {e}");
                process::exit(1);
            }
        }
    }
}

pub(crate) fn cmd_create(args: &[String]) {
    let mut cfg = CreateBenchConfig::default();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_create_usage();
                return;
            }
            "--creates" => {
                cfg.creates = parse_usize(next_arg(args, &mut i, "--creates"), "--creates")
            }
            "--warmup" => cfg.warmup = parse_usize(next_arg(args, &mut i, "--warmup"), "--warmup"),
            "--trials" => cfg.trials = parse_usize(next_arg(args, &mut i, "--trials"), "--trials"),
            "--pool-size" => {
                cfg.pool_size = parse_usize(next_arg(args, &mut i, "--pool-size"), "--pool-size");
            }
            "--platform" => cfg.platform = next_arg(args, &mut i, "--platform").to_owned(),
            "--runsc-bin" => {
                cfg.runsc_bin = Some(PathBuf::from(next_arg(args, &mut i, "--runsc-bin")));
            }
            "--runsc-platform" => {
                cfg.runsc_platform = next_arg(args, &mut i, "--runsc-platform").to_owned();
            }
            "--skip-runsc" => cfg.skip_runsc = true,
            "--restores" => {
                cfg.restores = parse_usize(next_arg(args, &mut i, "--restores"), "--restores");
            }
            "--skip-snapshot" => cfg.skip_snapshot = true,
            "--bin-dir" => cfg.bin_dir = Some(PathBuf::from(next_arg(args, &mut i, "--bin-dir"))),
            other => {
                eprintln!("error: unknown `create` option: {other}");
                print_create_usage();
                process::exit(2);
            }
        }
        i += 1;
    }
    match run_create_scoreboard(&cfg) {
        Ok(report) => print!("{report}"),
        Err(e) => {
            eprintln!("error: create scoreboard failed: {e}");
            process::exit(1);
        }
    }
}

pub(crate) fn cmd_snapshot(args: &[String]) {
    let mut cfg = SnapshotBenchConfig::default();
    let mut json = false;
    let mut save: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_snapshot_usage();
                return;
            }
            "--sizes" => {
                let raw = next_arg(args, &mut i, "--sizes");
                let mut sizes = Vec::new();
                for tok in raw.split(',') {
                    let tok = tok.trim();
                    if tok.is_empty() {
                        eprintln!("error: invalid --sizes `{raw}`: empty element");
                        process::exit(2);
                    }
                    match parse_byte_size(tok) {
                        Ok(sz) => sizes.push(sz),
                        Err(e) => {
                            eprintln!("error: invalid --sizes `{raw}`: {e}");
                            process::exit(2);
                        }
                    }
                }
                if sizes.is_empty() {
                    eprintln!("error: --sizes requires at least one size");
                    process::exit(2);
                }
                cfg.sizes = sizes;
            }
            "--clones" => {
                let raw = next_arg(args, &mut i, "--clones");
                let mut clones = Vec::new();
                for tok in raw.split(',') {
                    let tok = tok.trim();
                    let n = parse_usize(tok, "--clones");
                    if n == 0 {
                        eprintln!("error: invalid --clones `{raw}`: clone count must be >= 1");
                        process::exit(2);
                    }
                    clones.push(n);
                }
                if clones.is_empty() {
                    eprintln!("error: --clones requires at least one count");
                    process::exit(2);
                }
                cfg.clones = clones;
            }
            "--density-size" => {
                let raw = next_arg(args, &mut i, "--density-size");
                cfg.density_size = parse_byte_size(raw).unwrap_or_else(|e| {
                    eprintln!("error: invalid --density-size `{raw}`: {e}");
                    process::exit(2);
                });
            }
            "--skip-density" => cfg.skip_density = true,
            "--verify-scan" => cfg.verify_scan = true,
            "--work-dir" => {
                cfg.work_dir = Some(PathBuf::from(next_arg(args, &mut i, "--work-dir")));
            }
            "--platform" => cfg.platform = next_arg(args, &mut i, "--platform").to_owned(),
            "--runsc-bin" => {
                cfg.runsc_bin = Some(PathBuf::from(next_arg(args, &mut i, "--runsc-bin")));
            }
            "--runsc-platform" => {
                cfg.runsc_platform = next_arg(args, &mut i, "--runsc-platform").to_owned();
            }
            "--skip-runsc" => cfg.skip_runsc = true,
            "--skip-rvisor" => cfg.skip_rvisor = true,
            "--warden-bin" => {
                cfg.warden_bin = Some(PathBuf::from(next_arg(args, &mut i, "--warden-bin")));
            }
            "--bin-dir" => cfg.bin_dir = Some(PathBuf::from(next_arg(args, &mut i, "--bin-dir"))),
            "--probe-bin" => {
                cfg.probe_bin = Some(PathBuf::from(next_arg(args, &mut i, "--probe-bin")));
            }
            "--json" => json = true,
            "--save" => save = Some(PathBuf::from(next_arg(args, &mut i, "--save"))),
            "--compare" => compare = Some(PathBuf::from(next_arg(args, &mut i, "--compare"))),
            other => {
                eprintln!("error: unknown `snapshot` option: {other}");
                print_snapshot_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    let report = match run_snapshot_scoreboard(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench snapshot error: {e}");
            process::exit(1);
        }
    };

    if let Some(ref path) = save
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving snapshot report: {e}");
        process::exit(1);
    }

    if json {
        println!("{}", report.format_json());
    } else {
        print!("{}", report.format_table());
    }
    if let Some(ref path) = compare {
        match report.compare_baseline_file(path) {
            Ok(diff) => {
                if json {
                    eprint!("\n{diff}");
                } else {
                    print!("\n{diff}");
                }
            }
            Err(e) => {
                eprintln!("error comparing snapshot baseline: {e}");
                process::exit(1);
            }
        }
    }
}

pub(crate) fn cmd_runtime(args: &[String]) {
    let mut cfg = RuntimeBenchConfig::default();
    let mut json = false;
    let mut save: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_runtime_usage();
                return;
            }
            "--startup-iters" => {
                cfg.startup_iters =
                    parse_usize(next_arg(args, &mut i, "--startup-iters"), "--startup-iters");
            }
            "--syscall-iters" => {
                cfg.syscall_iters =
                    parse_usize(next_arg(args, &mut i, "--syscall-iters"), "--syscall-iters");
            }
            "--pagefault-pages" => {
                cfg.pagefault_pages = parse_usize(
                    next_arg(args, &mut i, "--pagefault-pages"),
                    "--pagefault-pages",
                );
            }
            "--runsc-bin" => {
                cfg.runsc_bin = Some(PathBuf::from(next_arg(args, &mut i, "--runsc-bin")));
            }
            "--runsc-platform" => {
                cfg.runsc_platform = next_arg(args, &mut i, "--runsc-platform").to_owned();
            }
            "--skip-runsc" => cfg.skip_runsc = true,
            "--warden-bin" => {
                cfg.warden_bin = Some(PathBuf::from(next_arg(args, &mut i, "--warden-bin")));
            }
            "--rvisor-platforms" => {
                cfg.rvisor_platforms.clear();
                for p in next_arg(args, &mut i, "--rvisor-platforms").split(',') {
                    let p = p.trim().to_ascii_lowercase();
                    if !p.is_empty() && p != "auto" && !cfg.rvisor_platforms.contains(&p) {
                        cfg.rvisor_platforms.push(p);
                    }
                }
            }
            "--probe-bin" => {
                cfg.probe_bin = Some(PathBuf::from(next_arg(args, &mut i, "--probe-bin")));
            }
            "--json" => json = true,
            "--save" => save = Some(PathBuf::from(next_arg(args, &mut i, "--save"))),
            "--compare" => compare = Some(PathBuf::from(next_arg(args, &mut i, "--compare"))),
            other => {
                eprintln!("error: unknown `runtime` option: {other}");
                print_runtime_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    let report = match run_runtime_scoreboard(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench runtime error: {e}");
            process::exit(1);
        }
    };

    if let Some(ref path) = save
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving runtime report: {e}");
        process::exit(1);
    }

    if json {
        println!("{}", report.format_json());
    } else {
        print!("{}", report.format_table());
    }
    if let Some(ref path) = compare {
        match report.compare_baseline_file(path) {
            Ok(diff) => {
                if json {
                    eprint!("\n{diff}");
                } else {
                    print!("\n{diff}");
                }
            }
            Err(e) => {
                eprintln!("error comparing runtime baseline: {e}");
                process::exit(1);
            }
        }
    }
}

pub(crate) fn cmd_workloads(args: &[String]) {
    let mut cfg = WorkloadBenchConfig::default();
    let mut json = false;
    let mut save: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_workloads_usage();
                return;
            }
            "--iters" => cfg.iters = parse_usize(next_arg(args, &mut i, "--iters"), "--iters"),
            "--busybox" => cfg.busybox = PathBuf::from(next_arg(args, &mut i, "--busybox")),
            "--ubuntu-rootfs" => {
                cfg.ubuntu_rootfs = Some(PathBuf::from(next_arg(args, &mut i, "--ubuntu-rootfs")));
            }
            "--runsc-bin" => {
                cfg.runsc_bin = Some(PathBuf::from(next_arg(args, &mut i, "--runsc-bin")));
            }
            "--runsc-platform" => {
                cfg.runsc_platform = next_arg(args, &mut i, "--runsc-platform").to_owned();
            }
            "--skip-runsc" => cfg.skip_runsc = true,
            "--warden-bin" => {
                cfg.warden_bin = Some(PathBuf::from(next_arg(args, &mut i, "--warden-bin")));
            }
            "--json" => json = true,
            "--save" => save = Some(PathBuf::from(next_arg(args, &mut i, "--save"))),
            other => {
                eprintln!("error: unknown `workloads` option: {other}");
                print_workloads_usage();
                process::exit(2);
            }
        }
        i += 1;
    }
    let report = match run_workloads(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench workloads error: {e}");
            process::exit(1);
        }
    };
    if let Some(ref path) = save
        && let Err(e) = report.save_json(path)
    {
        eprintln!("error saving workloads report: {e}");
        process::exit(1);
    }
    if json {
        println!("{}", report.format_json());
    } else {
        print!("{}", report.format_table());
    }
}

pub(crate) fn cmd_null_worker(args: &[String]) {
    let mut cfg = NullWorkerConfig::default();
    let mut has_cp = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_null_worker_usage();
                return;
            }
            "--control-plane" => {
                cfg.control_plane = next_arg(args, &mut i, "--control-plane").to_owned();
                has_cp = true;
            }
            "--listen" => {
                cfg.listen_addr = next_arg(args, &mut i, "--listen").to_owned();
            }
            "--capacity" => {
                cfg.capacity = parse_u32(next_arg(args, &mut i, "--capacity"), "--capacity");
            }
            "--identity" => {
                cfg.identity = next_arg(args, &mut i, "--identity").to_owned();
            }
            "--startup-delay-ms" => {
                let ms = parse_u64(
                    next_arg(args, &mut i, "--startup-delay-ms"),
                    "--startup-delay-ms",
                );
                cfg.startup_delay = Duration::from_millis(ms);
            }
            "--reclaimable" => {
                cfg.reclaimable = true;
            }
            "--reclaim-notice-ms" => {
                cfg.reclaim_notice_ms = parse_u32(
                    next_arg(args, &mut i, "--reclaim-notice-ms"),
                    "--reclaim-notice-ms",
                );
            }
            "--cpu-millis" => {
                cfg.cpu_millis = Some(parse_u32(
                    next_arg(args, &mut i, "--cpu-millis"),
                    "--cpu-millis",
                ));
            }
            "--memory-mib" => {
                cfg.memory_mib = Some(parse_u32(
                    next_arg(args, &mut i, "--memory-mib"),
                    "--memory-mib",
                ));
            }
            "--exit-retry-ms" => {
                let ms = parse_u64(next_arg(args, &mut i, "--exit-retry-ms"), "--exit-retry-ms");
                cfg.exit_retry_interval = Duration::from_millis(ms.max(1));
            }
            "--tombstone-ttl-ms" => {
                let ms = parse_u64(
                    next_arg(args, &mut i, "--tombstone-ttl-ms"),
                    "--tombstone-ttl-ms",
                );
                cfg.tombstone_ttl = Duration::from_millis(ms);
            }
            other => {
                eprintln!("error: unknown `null-worker` option: {other}");
                print_null_worker_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    if !has_cp || cfg.control_plane.is_empty() {
        eprintln!("error: `null-worker` requires --control-plane <host:port>");
        print_null_worker_usage();
        process::exit(2);
    }

    if let Err(e) = run_null_worker_with_shutdown(cfg, || {
        let signal = std::sync::Arc::default();
        #[cfg(unix)]
        for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            signal_hook::flag::register_usize(sig, std::sync::Arc::clone(&signal), sig as usize)
                .map_err(|e| format!("register signal {sig}: {e}"))?;
        }
        Ok(signal)
    }) {
        eprintln!("rvisor-bench null-worker error: {e}");
        process::exit(1);
    }
}

pub(crate) fn cmd_loadgen(args: &[String]) {
    let mut cfg = LoadgenConfig::default();
    let mut has_target = false;
    let mut has_requests = false;
    let mut has_concurrency = false;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_loadgen_usage();
                return;
            }
            "--target" => {
                cfg.target = next_arg(args, &mut i, "--target").to_owned();
                has_target = true;
            }
            "--requests" => {
                cfg.requests = parse_usize(next_arg(args, &mut i, "--requests"), "--requests");
                has_requests = true;
            }
            "--concurrency" => {
                cfg.concurrency =
                    parse_usize(next_arg(args, &mut i, "--concurrency"), "--concurrency");
                has_concurrency = true;
            }
            "--retries" => {
                cfg.retries = parse_usize(next_arg(args, &mut i, "--retries"), "--retries");
            }
            "--terminate" => {
                cfg.terminate = true;
            }
            "--tier" => {
                let raw = next_arg(args, &mut i, "--tier");
                cfg.tier = LoadgenTier::parse(raw).unwrap_or_else(|e| {
                    eprintln!("error: {e}");
                    process::exit(2);
                });
            }
            "--json" => {
                json = true;
            }
            other => {
                eprintln!("error: unknown `loadgen` option: {other}");
                print_loadgen_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    if !has_target || !has_requests || !has_concurrency {
        eprintln!(
            "error: `loadgen` requires --target <http://host:port>, --requests <n>, and --concurrency <c>"
        );
        print_loadgen_usage();
        process::exit(2);
    }

    match run_loadgen(&cfg) {
        Ok(report) => {
            if json {
                println!("{}", report.format_json());
            } else {
                print!("{}", report.format_human());
            }
        }
        Err(e) => {
            eprintln!("rvisor-bench loadgen error: {e}");
            process::exit(2);
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum ChatterCliAction {
    Help,
    Run(ChatterConfig),
}

pub(super) fn parse_chatter_args(args: &[String]) -> Result<ChatterCliAction, String> {
    let mut cfg = ChatterConfig::default();
    let mut has_rate = false;
    let mut i = 1;

    let take_val = |args: &[String], i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} requires an argument"))
    };

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ChatterCliAction::Help),
            "--bytes-per-sec" => {
                let raw = take_val(args, &mut i, "--bytes-per-sec")?;
                cfg.bytes_per_sec = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --bytes-per-sec `{raw}`: {e}"))?;
                has_rate = true;
            }
            "--seconds" => {
                let raw = take_val(args, &mut i, "--seconds")?;
                let secs = raw
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --seconds `{raw}`: {e}"))?;
                cfg.seconds = Some(secs);
            }
            "--bytes" => {
                let raw = take_val(args, &mut i, "--bytes")?;
                let n = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --bytes `{raw}`: {e}"))?;
                cfg.bytes = Some(n);
            }
            "--body" => {
                let raw = take_val(args, &mut i, "--body")?;
                cfg.body = ChatterBody::parse(&raw)?;
            }
            "--seed" => {
                let raw = take_val(args, &mut i, "--seed")?;
                cfg.seed = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --seed `{raw}`: {e}"))?;
            }
            other => return Err(format!("unknown `chatter` option: {other}")),
        }
        i += 1;
    }

    if !has_rate {
        return Err("`chatter` requires --bytes-per-sec <R>".to_owned());
    }
    cfg.validate()?;
    Ok(ChatterCliAction::Run(cfg))
}

pub(crate) fn cmd_chatter(args: &[String]) {
    let cfg = match parse_chatter_args(args) {
        Ok(ChatterCliAction::Help) => {
            print_chatter_usage();
            return;
        }
        Ok(ChatterCliAction::Run(cfg)) => cfg,
        Err(e) => {
            eprintln!("error: {e}");
            print_chatter_usage();
            process::exit(2);
        }
    };

    match run_chatter(&cfg) {
        Ok(summary) => {
            eprintln!("{}", summary.format_json());
        }
        Err(e) => {
            eprintln!("rvisor-bench chatter error: {e}");
            process::exit(1);
        }
    }
}

pub(crate) fn cmd_cutover(args: &[String]) {
    let mut cfg = CutoverBenchConfig::default();
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_cutover_usage();
                return;
            }
            "--fds" => {
                let raw = next_arg(args, &mut i, "--fds");
                let mut counts = Vec::new();
                for tok in raw.split(',') {
                    let tok = tok.trim();
                    if tok.is_empty() {
                        eprintln!("error: invalid --fds `{raw}`: empty element");
                        process::exit(2);
                    }
                    let n = parse_usize(tok, "--fds");
                    if n == 0 {
                        eprintln!("error: invalid --fds `{raw}`: FD count must be >= 1");
                        process::exit(2);
                    }
                    counts.push(n);
                }
                if counts.is_empty() {
                    eprintln!("error: --fds requires at least one FD count");
                    process::exit(2);
                }
                cfg.fd_counts = counts;
            }
            "--iters" => {
                cfg.iters = parse_usize(next_arg(args, &mut i, "--iters"), "--iters");
                if cfg.iters == 0 {
                    eprintln!("error: --iters must be >= 1");
                    process::exit(2);
                }
            }
            "--warmup" => {
                cfg.warmup = parse_usize(next_arg(args, &mut i, "--warmup"), "--warmup");
            }
            "--json" => json = true,
            other => {
                eprintln!("error: unknown `cutover` option: {other}");
                print_cutover_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    let report = match run_cutover_benchmark(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rvisor-bench cutover error: {e}");
            process::exit(1);
        }
    };

    if json {
        println!("{}", report.format_json());
    } else {
        print!("{}", report.format_table());
    }
}
