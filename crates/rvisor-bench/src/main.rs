#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;
use std::process;
use std::time::Duration;

use rvisor_bench::gpu_parity::RestoreFault;
use rvisor_bench::null_worker::run_null_worker_with_shutdown;
use rvisor_bench::workloads::{WorkloadBenchConfig, run_workloads};
use rvisor_bench::{
    ChatterBody, ChatterConfig, CreateBenchConfig, CutoverBenchConfig, DrainConfig,
    DrainWorkerKind, GpuBenchConfig, GpuParityConfig, GpuScoreboardReport, GpuSnapshotConfig,
    GpuSnapshotReport, GpuWorkload, JoinReport, JoinTarget, LoadgenConfig, LoadgenTier,
    NullWorkerConfig, RuntimeBenchConfig, SnapshotBenchConfig, compare_gpu_reports,
    compare_gpu_snapshot_reports, parse_byte_size, run_chatter, run_create_scoreboard,
    run_cutover_benchmark, run_drain_scoreboard, run_exec_blue_helper, run_exec_green_helper,
    run_gpu_parity_scoreboard, run_gpu_scoreboard, run_gpu_snapshot_scoreboard, run_loadgen,
    run_runtime_scoreboard, run_scm_green_helper, run_snapshot_scoreboard,
};

fn print_usage() {
    eprintln!(
        "Usage: rvisor-bench <subcommand> [options]\n\
         \x20      rvisor-bench -V | --version\n\n\
         Subcommands:\n\
         \x20 list                      List available benchmarks and scoreboards\n\
         \x20 join [options]            Run the worker join scoreboard (--live, --ssh, --json, --save, --compare)\n\
         \x20 drain [options]           Run the spot worker drain scoreboard (--sim, --live, --worker, --jobs, --notice-ms, --json, --save, --compare)\n\
         \x20 runtime [options]         Run the 3-column runtime scoreboard (native | runsc | rvisor)\n\
         \x20 workloads [options]       Run real-workload rows (busybox, glibc, bash prompt) in the same 3 columns\n\
         \x20 gpu [options]             Run the 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden)\n\
         \x20 gpu-snapshot [options]    Run the Step 13 GPU snapshot, UUID-remap clone, UVM refusal & handover scoreboard\n\
         \x20 create [options]          Run the end-to-end create scoreboard through the control plane\n\
         \x20 snapshot [options]        Run the 3-column snapshot size-scaling and multi-clone PSS density scoreboard\n\
         \x20 cutover [options]         Run the hermetic live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd)\n\
         \x20 null-worker [options]     Run the protocol null worker (package N5)\n\
         \x20 loadgen [options]         Run the control-plane load generator (package N5)\n\
         \x20 chatter [options]         Emit a paced, self-describing log stream to stdout"
    );
}

fn print_join_usage() {
    eprintln!(
        "Usage: rvisor-bench join [options]\n\n\
         Options:\n\
         \x20 --local                   Local target (default)\n\
         \x20 --ssh <target>            Remote SSH target label\n\
         \x20 --live                    Measure live loopback null-worker spawn -> join -> first admit\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

fn print_drain_usage() {
    eprintln!(
        "Usage: rvisor-bench drain [options]\n\n\
         Options:\n\
         \x20 --sim                     Run local NullWorkerState protocol drain simulation\n\
         \x20 --live                    Measure live loopback worker drain over rvisor-protocol\n\
         \x20 --worker <null|real>      Worker kind for --live (default: null)\n\
         \x20 --jobs <n>                Active jobs (default: 100 for --sim/null, 8 for --live --worker real)\n\
         \x20 --gpu-checkpointable-jobs <n>\n\
         \x20                           Checkpointable compute-only GPU sandboxes in --sim mode (default: 0)\n\
         \x20 --gpu-non-checkpointable-jobs <n>\n\
         \x20                           Non-checkpointable GPU sandboxes (UVM/MIG/graphics) in --sim mode (default: 0)\n\
         \x20 --gpu-vram-mib <mib>      Simulated VRAM per checkpointable GPU sandbox in MiB (default: 256)\n\
         \x20 --gpu-checkpoint-bw-mib-s <mib/s>\n\
         \x20                           Simulated GPU VRAM checkpoint bandwidth in MiB/s (default: 2048)\n\
         \x20 --with-gpu                Convenience flag: sets 2 checkpointable + 2 non-checkpointable GPU jobs if both are 0\n\
         \x20 --notice-ms <ms>          Spot reclaim notice window in ms (default: 30000)\n\
         \x20 --grace-ms <ms>           Terminate grace window in ms (default: 5000)\n\
         \x20 --bin-dir <dir>           Directory with rvisor-worker and rvisor-warden (default: own dir)\n\
         \x20 --platform <name>         RVISOR_PLATFORM for --worker real (default: systrap on x86-64, ptrace on arm64)\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

fn print_runtime_usage() {
    eprintln!(
        "Usage: rvisor-bench runtime [options]\n\n\
         Options:\n\
         \x20 --startup-iters <n>       Start-up latency iterations per runner (default: 10)\n\
         \x20 --syscall-iters <n>       getpid() loop iterations (default: 200000)\n\
         \x20 --pagefault-pages <n>     4 KiB anonymous pages touched (default: 1024)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --warden-bin <path>       Path to rvisor-warden binary (--run <elf>)\n\
         \x20 --rvisor-platforms <list> Comma-separated RVISOR_PLATFORM values, one rvisor column each\n\
         \x20 --probe-bin <path>        Prebuilt static probe binary\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

fn print_workloads_usage() {
    eprintln!(
        "Usage: rvisor-bench workloads [options]\n\n\
         Options:\n\
         \x20 --iters <n>               Measured runs per cell, one sandbox each, after one warm-up (default: 10)\n\
         \x20 --busybox <path>          Static busybox (default: target/fixtures/<arch>-linux-musl/busybox)\n\
         \x20 --ubuntu-rootfs <dir>     Ubuntu root (default: target/fixtures/<arch>-linux-gnu/ubuntu-rootfs)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --warden-bin <path>       Path to rvisor-warden binary (--rootfs <dir> --run <path>)\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path"
    );
}

fn print_create_usage() {
    eprintln!(
        "Usage: rvisor-bench create [options]\n\n\
         Options:\n\
         \x20 --creates <n>             Measured creates per column per trial (default: 100)\n\
         \x20 --warmup <n>              Unmeasured warm-up runs per column (default: 5)\n\
         \x20 --trials <n>              Back-to-back trials (default: 3)\n\
         \x20 --pool-size <n>           Pre-started warden pool for the pooled row, 0 skips it (default: 4)\n\
         \x20 --platform <name>         RVISOR_PLATFORM for rvisor wardens (default: systrap on x86-64)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --restores <n>            runsc checkpoint+restore cycles per trial beside the clone/resume rows (default: 100, the same n as --creates)\n\
         \x20 --skip-snapshot           Skip the clone, stop, resume and runsc checkpoint/restore rows\n\
         \x20 --bin-dir <dir>           Directory with scheduler/api/worker/warden binaries (default: own dir)"
    );
}

fn print_snapshot_usage() {
    eprintln!(
        "Usage: rvisor-bench snapshot [options]\n\n\
         Options:\n\
         \x20 --sizes <csv>             Comma-separated dirty memory sizes (default: 4m,64m,256m)\n\
         \x20 --clones <csv>            Comma-separated concurrent clone counts for density (default: 1,4,8)\n\
         \x20 --density-size <size>     Dirty memory size per clone for density (default: 16m)\n\
         \x20 --skip-density            Skip Part B (multi-clone density)\n\
         \x20 --verify-scan             Run full-scan verified restore (ready + full-scan + mincore residency)\n\
         \x20 --work-dir <dir>          Base directory for temporary checkpoints/blobs (default: system temp; e.g. /dev/shm for tmpfs)\n\
         \x20 --platform <name>         RVISOR_PLATFORM for rvisor wardens (default: systrap on x86-64, auto on arm64)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --skip-rvisor             Skip rvisor column\n\
         \x20 --warden-bin <path>       Path to rvisor-warden binary\n\
         \x20 --bin-dir <dir>           Directory with scheduler/api/worker/warden binaries (default: own dir)\n\
         \x20 --probe-bin <path>        Prebuilt static probe binary\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

fn print_null_worker_usage() {
    eprintln!(
        "Usage: rvisor-bench null-worker --control-plane <host:port> [options]\n\n\
         Options:\n\
         \x20 --control-plane <host:port>  Control-plane TCP endpoint (required)\n\
         \x20 --listen <host:port>         Local listen address (default: 127.0.0.1:0)\n\
         \x20 --capacity <n>               Max concurrent active sandboxes (default: 1024)\n\
         \x20 --identity <name>            Worker identity string\n\
         \x20 --startup-delay-ms <ms>      Async delay before SpawnReadyEvent (default: 0)\n\
         \x20 --reclaimable                Advertise worker as reclaimable/spot\n\
         \x20 --reclaim-notice-ms <ms>     Reclaim notice window in ms (default: 0)\n\
         \x20 --cpu-millis <n>             Enforced CPU budget in millicores\n\
         \x20 --memory-mib <n>             Enforced memory budget in MiB\n\
         \x20 --exit-retry-ms <ms>         ExitReport retry interval in ms (default: 1000)\n\
         \x20 --tombstone-ttl-ms <ms>      Cancel tombstone TTL in ms (default: 300000)"
    );
}

fn print_loadgen_usage() {
    eprintln!(
        "Usage: rvisor-bench loadgen --target <http://host:port> --requests <n> --concurrency <c> [options]\n\n\
         Options:\n\
         \x20 --target <http://host:port>  Target API endpoint (required)\n\
         \x20 --requests <n>               Number of distinct sandbox creates (required)\n\
         \x20 --concurrency <c>            Concurrent worker threads (required)\n\
         \x20 --retries <r>                Deliberate duplicate retries (default: 0)\n\
         \x20 --terminate                  Also terminate each created sandbox\n\
         \x20 --tier <on-demand|spot>      Job tier (default: on-demand)\n\
         \x20 --json                       Emit compact JSON report"
    );
}

fn print_chatter_usage() {
    eprintln!(
        "Usage: rvisor-bench chatter --bytes-per-sec <R> [options]\n\n\
         Options:\n\
         \x20 --bytes-per-sec <R>                  Target output rate in bytes/sec (required, > 0)\n\
         \x20 --seconds <T>                        Stop after T seconds (optional)\n\
         \x20 --bytes <N>                          Stop after writing at least N bytes (optional)\n\
         \x20 --body <build|traceback|json|progress|mixed>\n\
         \x20                                      Body generator kind (default: mixed)\n\
         \x20 --seed <S>                           Deterministic generator seed (default: 1)\n\n\
         When stdout is blocked, the summary is written once the pipe drains or closes."
    );
}

fn next_arg<'a>(args: &'a [String], i: &mut usize, flag: &str) -> &'a str {
    *i += 1;
    let Some(val) = args.get(*i) else {
        eprintln!("error: {flag} requires an argument");
        process::exit(2);
    };
    val.as_str()
}

fn parse_u32(val: &str, flag: &str) -> u32 {
    val.parse::<u32>().unwrap_or_else(|e| {
        eprintln!("error: invalid {flag} `{val}`: {e}");
        process::exit(2);
    })
}

fn parse_u64(val: &str, flag: &str) -> u64 {
    val.parse::<u64>().unwrap_or_else(|e| {
        eprintln!("error: invalid {flag} `{val}`: {e}");
        process::exit(2);
    })
}

fn parse_usize(val: &str, flag: &str) -> usize {
    val.parse::<usize>().unwrap_or_else(|e| {
        eprintln!("error: invalid {flag} `{val}`: {e}");
        process::exit(2);
    })
}

fn cmd_join(args: &[String]) {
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

fn cmd_drain(args: &[String]) {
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

fn cmd_create(args: &[String]) {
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

fn cmd_snapshot(args: &[String]) {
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

fn cmd_runtime(args: &[String]) {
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

fn cmd_workloads(args: &[String]) {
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

fn cmd_null_worker(args: &[String]) {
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

fn cmd_loadgen(args: &[String]) {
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
enum ChatterCliAction {
    Help,
    Run(ChatterConfig),
}

fn parse_chatter_args(args: &[String]) -> Result<ChatterCliAction, String> {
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

fn cmd_chatter(args: &[String]) {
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

fn print_cutover_usage() {
    eprintln!(
        "Usage: rvisor-bench cutover [options]\n\n\
         Options:\n\
         \x20 --fds <csv>               Comma-separated active FD counts (default: 1,16,64,256)\n\
         \x20 --iters <n>               Measured iterations per FD count (default: 10)\n\
         \x20 --warmup <n>              Unmeasured warm-up iterations per FD count (default: 1)\n\
         \x20 --json                    Emit compact JSON report"
    );
}

fn cmd_cutover(args: &[String]) {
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

fn print_gpu_usage() {
    eprintln!(
        "Usage: rvisor-bench gpu [options]\n\n\
         Options:\n\
         \x20 --iters <n>                 Measured runs per workload/column (default: 3, must be >= 1)\n\
         \x20 --warmup <n>                Unmeasured warm-up runs per workload/column (default: 1)\n\
         \x20 --workloads <csv>           Comma-separated workloads: nvidia-smi,cuda_plain,cuda_uvm,torch,ckpt_cycle\n\
         \x20 --runsc-bin <path>          Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>     runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc                Skip runsc --nvproxy column\n\
         \x20 --warden-bin <path>         Path to rvisor-warden binary (default: sibling of current exe)\n\
         \x20 --broker-bin <path>         Path to rvisor-warden-gpuio binary (default: sibling of current exe)\n\
         \x20 --rvisor-platform <name>    rvisor-warden --platform value (default: systrap on x86_64, ptrace on arm64)\n\
         \x20 --image <blob-id>           RVIM image blob ID hex (requires --blob-dir; assembled automatically if omitted)\n\
         \x20 --blob-dir <dir>            Blob directory for --image\n\
         \x20 --rootfs <dir>              Rootfs directory for rvisor-warden --rootfs\n\
         \x20 --driver-layer <dir>        Host NVIDIA userspace layer for --nvidia-driver-layer\n\
         \x20 --guest-uuid <uuid|none>    Virtual GPU UUID inside sandbox via guest-uuid= (default: GPU-11111111-2222-3333-4444-555555555555)\n\
         \x20 --guest-pci <addr|none>     Virtual PCI bus address dddd:bb:ss.f via guest-pci= (default: 0000:00:00.0)\n\
         \x20 --torch-python <path>       Python with CUDA-enabled PyTorch (or TORCH_PYTHON env)\n\
         \x20 --cold                      Do not hold /dev/nvidia0 open during the run\n\
         \x20 --require-gpu               Exit non-zero if no /dev/nvidiactl or nvidia module is present\n\
         \x20 --self-test                 Deterministic offline self-test (no GPU, runsc, or root needed)\n\
         \x20 --json                      Emit compact JSON report\n\
         \x20 --save <path>               Save JSON report to path\n\
         \x20 --compare <path>            Compare against saved JSON baseline"
    );
}

#[derive(Debug, PartialEq)]
enum GpuCliAction {
    Help,
    Run {
        config: Box<GpuBenchConfig>,
        json: bool,
        save: Option<PathBuf>,
        compare: Option<PathBuf>,
    },
}

fn split_long_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((k, v)) if k.starts_with("--") => (k, Some(v)),
        _ => (arg, None),
    }
}

fn take_flag_val(
    args: &[String],
    i: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_owned());
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{flag} requires an argument"))
}

fn reject_inline_val(flag: &str, inline: Option<&str>) -> Result<(), String> {
    if inline.is_some() {
        Err(format!("{flag} does not take a value"))
    } else {
        Ok(())
    }
}

fn parse_gpu_args(args: &[String], torch_env: Option<PathBuf>) -> Result<GpuCliAction, String> {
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

fn cmd_gpu(args: &[String]) {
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

const GPU_PARITY_USAGE: &str = "Usage: rvisor-bench gpu-parity [options]\n\n\
     Options:\n\
     \x20 --vram-sizes <csv>       Device memory sizes (default: 1GiB,4GiB)\n\
     \x20 --runs <n>               Repeats per column and size (default: 3)\n\
     \x20 --columns <csv>          Columns to run: native,runsc,warden (default: all)\n\
     \x20 --warden <path>          Path to rvisor-warden\n\
     \x20 --gpuio-broker <path>    Path to rvisor-warden-gpuio\n\
     \x20 --cuda-checkpoint <path> Path to the driver's cuda-checkpoint tool\n\
     \x20 --runsc <path>           Path to runsc\n\
     \x20 --keep-cache             Keep the snapshot files' page cache before a clone or restore\n\
     \x20 --clone                  Clone on the source GPU while it serves (warden column only, incompatible with --restore-fault)\n\
     \x20                         Drops the snapshot files' page cache before the clone unless --keep-cache is set\n\
     \x20 --restore-fault <stall-broker|terminate>\n\
     \x20                         Inject a fault during restore (requires --columns warden)\n\
     \x20 --restore-fault-after <seconds>\n\
     \x20                         Delay before injecting --restore-fault (1 to 599 seconds, default: 30)\n\
     \x20 --restore-fault-reply-within <seconds>\n\
     \x20                         Maximum seconds from --restore-fault to its reply (positive integer, optional)\n\
     \x20 --json <path>            Write every repeat as JSON to <path>\n\
     \x20 -h, --help               Show this help message";

fn parse_gpu_parity_args(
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

fn cmd_gpu_parity(args: &[String]) {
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

fn print_gpu_snapshot_usage() {
    eprintln!(
        "Usage: rvisor-bench gpu-snapshot [options]\n\n\
         Options:\n\
         \x20 --vram-sizes <csv>          Comma-separated VRAM sizes (default: 64MiB,256MiB,1GiB)\n\
         \x20 --runs <n>                  Measured runs per scenario/size (default: 3, must be >= 1)\n\
         \x20 --warden <path>             Path to rvisor-warden binary\n\
         \x20 --gpuio-broker <path>       Path to rvisor-warden-gpuio binary\n\
         \x20 --cuda-probe <path>         Path to CUDA probe binary for snapshot & clone scenarios\n\
         \x20 --uvm-probe <path>          Path to CUDA+UVM probe binary for refusal & handover scenarios\n\
         \x20 --gpu-uuids <csv>           Optional comma-separated GPU UUIDs (source,target)\n\
         \x20 --json [path]               Write JSON report to <path>, or print JSON to stdout if omitted\n\
         \x20 --save <path>               Save JSON report to <path>\n\
         \x20 --compare <path>            Compare against saved JSON baseline\n\
         \x20 --max-regression-pct <pct>  Max allowed p50 latency regression % for --compare (default: 15.0)\n\
         \x20 --allow-unavailable         Exit 0 with truthful N/A cells when host prerequisites are missing\n\
         \x20 --require-native            Exit non-zero if any native prerequisite is missing (default)\n\
         \x20 --self-test                 Deterministic offline verification (no GPU, runsc, or root needed)\n\
         \x20 -h, --help                  Show this help message"
    );
}

#[derive(Debug, PartialEq)]
enum GpuSnapshotCliAction {
    Help,
    Run {
        config: Box<GpuSnapshotConfig>,
        json_stdout: bool,
        json_path: Option<PathBuf>,
        compare: Option<PathBuf>,
    },
}

fn parse_gpu_snapshot_args(args: &[String]) -> Result<GpuSnapshotCliAction, String> {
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

fn cmd_gpu_snapshot(args: &[String]) {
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

fn evaluate_gpu_snapshot_exit_code(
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

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        process::exit(2);
    };

    match cmd {
        "list" => {
            println!(
                "join         Worker join scoreboard (download, shell->accept, shell->interactive)"
            );
            println!(
                "drain        Spot worker drain scoreboard (completeness first, speed second)"
            );
            println!("runtime      Three-column runtime scoreboard (native | runsc | rvisor)");
            println!("workloads    Real-workload rows in the same three columns (issue 353)");
            println!(
                "gpu          Three-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden)"
            );
            println!(
                "gpu-snapshot Step 13 GPU snapshot, UUID-remap clone, UVM refusal & handover scoreboard"
            );
            println!(
                "gpu-parity   GPU checkpoint and restore in three columns (native | runsc | warden)"
            );
            println!(
                "create       End-to-end create latency through the control plane, with stages"
            );
            println!(
                "snapshot     Three-column snapshot size-scaling and multi-clone PSS density (S7)"
            );
            println!(
                "cutover      Live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd)"
            );
            println!("null-worker  Protocol null worker speaking rvisor-protocol (package N5)");
            println!("loadgen      Concurrent control-plane load generator (package N5)");
            println!(
                "chatter      Paced self-describing log stream generator for log-collection tests"
            );
        }
        "join" => cmd_join(&args),
        "drain" => cmd_drain(&args),
        "runtime" => cmd_runtime(&args),
        "workloads" => cmd_workloads(&args),
        "gpu" => cmd_gpu(&args),
        "gpu-snapshot" => cmd_gpu_snapshot(&args),
        "gpu-parity" => cmd_gpu_parity(&args),
        "create" => cmd_create(&args),
        "snapshot" => cmd_snapshot(&args),
        "cutover" => cmd_cutover(&args),
        "_cutover-scm-green" => {
            if let Err(e) = run_scm_green_helper(&args) {
                eprintln!("_cutover-scm-green error: {e}");
                process::exit(1);
            }
        }
        "_cutover-exec-blue" => {
            if let Err(e) = run_exec_blue_helper(&args) {
                eprintln!("_cutover-exec-blue error: {e}");
                process::exit(1);
            }
        }
        "_cutover-exec-green" => {
            if let Err(e) = run_exec_green_helper(&args) {
                eprintln!("_cutover-exec-green error: {e}");
                process::exit(1);
            }
        }
        "null-worker" => cmd_null_worker(&args),
        "loadgen" => cmd_loadgen(&args),
        "chatter" => cmd_chatter(&args),
        "-V" | "--version" => println!("{}", rvisor_bench::version_string()),
        "-h" | "--help" | "help" => print_usage(),
        other => {
            eprintln!("error: unknown benchmark `{other}`");
            print_usage();
            process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn gpu_cli_defaults_and_flags() {
        let act = parse_gpu_args(&s(&["gpu"]), None).unwrap();
        let GpuCliAction::Run {
            config,
            json,
            save,
            compare,
        } = act
        else {
            panic!("expected Run");
        };
        assert_eq!(config.iters, 3);
        assert_eq!(config.warmup, 1);
        assert_eq!(
            config.guest_uuid.as_deref(),
            Some(rvisor_bench::gpu::DEFAULT_GUEST_UUID)
        );
        assert_eq!(
            config.guest_pci.as_deref(),
            Some(rvisor_bench::gpu::DEFAULT_GUEST_PCI)
        );
        assert!(!config.self_test);
        assert!(!json);
        assert!(save.is_none());
        assert!(compare.is_none());

        let act = parse_gpu_args(
            &s(&[
                "gpu",
                "--iters",
                "5",
                "--warmup",
                "2",
                "--workloads",
                "nvidia-smi,cuda_uvm",
                "--runsc-platform",
                "kvm",
                "--skip-runsc",
                "--rvisor-platform",
                "ptrace",
                "--image",
                "abc123",
                "--blob-dir",
                "/tmp/blobs",
                "--driver-layer",
                "/tmp/layer",
                "--guest-uuid",
                "GPU-00000000-1111-2222-3333-444444444444",
                "--guest-pci",
                "none",
                "--cold",
                "--require-gpu",
                "--self-test",
                "--json",
                "--save",
                "/tmp/out.json",
                "--compare",
                "/tmp/base.json",
            ]),
            Some(PathBuf::from("/env/python")),
        )
        .unwrap();
        let GpuCliAction::Run {
            config,
            json,
            save,
            compare,
        } = act
        else {
            panic!("expected Run");
        };
        assert_eq!(config.iters, 5);
        assert_eq!(config.warmup, 2);
        assert_eq!(
            config.workloads,
            vec![GpuWorkload::NvidiaSmi, GpuWorkload::CudaUvm]
        );
        assert_eq!(config.runsc_platform, "kvm");
        assert!(config.skip_runsc);
        assert_eq!(config.rvisor_platform, "ptrace");
        assert_eq!(config.image.as_deref(), Some("abc123"));
        assert_eq!(config.blob_dir, Some(PathBuf::from("/tmp/blobs")));
        assert_eq!(config.driver_layer, Some(PathBuf::from("/tmp/layer")));
        assert_eq!(
            config.guest_uuid.as_deref(),
            Some("GPU-00000000-1111-2222-3333-444444444444")
        );
        assert!(config.guest_pci.is_none());
        assert_eq!(config.torch_python, Some(PathBuf::from("/env/python")));
        assert!(config.cold);
        assert!(config.require_gpu);
        assert!(config.self_test);
        assert!(json);
        assert_eq!(save, Some(PathBuf::from("/tmp/out.json")));
        assert_eq!(compare, Some(PathBuf::from("/tmp/base.json")));
    }

    #[test]
    fn gpu_cli_rejects_invalid_args() {
        assert!(parse_gpu_args(&s(&["gpu", "--iters", "0"]), None).is_err());
        assert!(parse_gpu_args(&s(&["gpu", "--workloads", "nope"]), None).is_err());
        assert!(parse_gpu_args(&s(&["gpu", "--image", "deadbeef"]), None).is_err());
        assert!(parse_gpu_args(&s(&["gpu", "--unknown-flag"]), None).is_err());
        assert!(parse_gpu_args(&s(&["gpu", "--self-test=1"]), None).is_err());
        assert!(parse_gpu_args(&s(&["gpu", "--skip-runsc=true"]), None).is_err());
        assert_eq!(
            parse_gpu_args(&s(&["gpu", "--help"]), None).unwrap(),
            GpuCliAction::Help
        );
    }

    #[test]
    fn gpu_cli_accepts_equals_spelling() {
        let both = |sub: &str, pairs: &[(&str, &str)]| {
            let mut eq = vec![sub.to_owned()];
            let mut sp = vec![sub.to_owned()];
            for &(k, v) in pairs {
                eq.push(format!("{k}={v}"));
                sp.push(k.to_owned());
                sp.push(v.to_owned());
            }
            (eq, sp)
        };
        let (eq, sp) = both(
            "gpu",
            &[
                ("--iters", "5"),
                ("--warmup", "2"),
                ("--workloads", "nvidia-smi,ckpt_cycle"),
                ("--runsc-bin", "/opt/runsc"),
                ("--runsc-platform", "kvm"),
                ("--warden-bin", "/opt/warden"),
                ("--broker-bin", "/opt/broker"),
                ("--rvisor-platform", "ptrace"),
                ("--image", "abc123"),
                ("--blob-dir", "/tmp/blobs"),
                ("--driver-layer", "/tmp/layer"),
                ("--guest-uuid", "none"),
                ("--guest-pci", "none"),
                ("--save", "/tmp/out.json"),
                ("--compare", "/tmp/base.json"),
            ],
        );
        assert_eq!(
            parse_gpu_args(&eq, None).unwrap(),
            parse_gpu_args(&sp, None).unwrap()
        );

        let (eq, sp) = both(
            "gpu-snapshot",
            &[
                ("--vram-sizes", "64MiB,512MiB"),
                ("--runs", "4"),
                ("--warden", "/opt/w"),
                ("--gpuio-broker", "/opt/b"),
                ("--json", "/tmp/s.json"),
            ],
        );
        assert_eq!(
            parse_gpu_snapshot_args(&eq).unwrap(),
            parse_gpu_snapshot_args(&sp).unwrap()
        );
        assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--self-test=1"])).is_err());
    }

    #[test]
    fn gpu_snapshot_cli_defaults_flags_and_errors() {
        let act = parse_gpu_snapshot_args(&s(&["gpu-snapshot"])).unwrap();
        let GpuSnapshotCliAction::Run {
            config,
            json_stdout,
            json_path,
            compare,
        } = act
        else {
            panic!("expected Run");
        };
        assert_eq!(config.runs, 3);
        assert_eq!(config.vram_sizes.len(), 3);
        assert!(!config.allow_unavailable);
        assert!(!config.self_test);
        assert!(!json_stdout);
        assert!(json_path.is_none());
        assert!(compare.is_none());

        let act = parse_gpu_snapshot_args(&s(&[
            "gpu-snapshot",
            "--vram-sizes",
            "64MiB,512MiB",
            "--runs",
            "5",
            "--warden",
            "/opt/rvisor-warden",
            "--gpuio-broker",
            "/opt/rvisor-warden-gpuio",
            "--cuda-probe",
            "/opt/cuda_probe",
            "--uvm-probe",
            "/opt/uvm_probe",
            "--gpu-uuids",
            "GPU-1,GPU-2",
            "--json",
            "/tmp/snap.json",
            "--compare",
            "/tmp/base.json",
            "--allow-unavailable",
            "--self-test",
        ]))
        .unwrap();
        let GpuSnapshotCliAction::Run {
            config,
            json_stdout,
            json_path,
            compare,
        } = act
        else {
            panic!("expected Run");
        };
        assert_eq!(config.vram_sizes, vec![64 * 1024 * 1024, 512 * 1024 * 1024]);
        assert_eq!(config.runs, 5);
        assert_eq!(config.warden, Some(PathBuf::from("/opt/rvisor-warden")));
        assert_eq!(
            config.gpuio_broker,
            Some(PathBuf::from("/opt/rvisor-warden-gpuio"))
        );
        assert_eq!(config.cuda_probe, Some(PathBuf::from("/opt/cuda_probe")));
        assert_eq!(config.uvm_probe, Some(PathBuf::from("/opt/uvm_probe")));
        assert_eq!(config.gpu_uuids, vec!["GPU-1", "GPU-2"]);
        assert!(config.allow_unavailable);
        assert!(config.self_test);
        assert!(!json_stdout);
        assert_eq!(json_path, Some(PathBuf::from("/tmp/snap.json")));
        assert_eq!(compare, Some(PathBuf::from("/tmp/base.json")));

        // `--json` with no following path prints JSON to stdout.
        let act = parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--self-test", "--json"])).unwrap();
        let GpuSnapshotCliAction::Run {
            json_stdout,
            json_path,
            ..
        } = act
        else {
            panic!("expected Run");
        };
        assert!(json_stdout);
        assert!(json_path.is_none());

        // Invalid flags and values rejected.
        assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--runs", "0"])).is_err());
        assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--vram-sizes", "0MiB"])).is_err());
        assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--bogus"])).is_err());
        assert_eq!(
            parse_gpu_snapshot_args(&s(&["gpu-snapshot", "-h"])).unwrap(),
            GpuSnapshotCliAction::Help
        );
    }

    #[test]
    fn gpu_snapshot_cli_rejects_empty_json_path_in_both_spellings() {
        let eq_err = parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--json="])).unwrap_err();
        let sp_err = parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--json", ""])).unwrap_err();
        assert_eq!(eq_err, "--json requires a non-empty path");
        assert_eq!(sp_err, eq_err);
    }

    #[test]
    fn gpu_parity_cli_parses_both_spellings_and_rejects_bad_input() {
        let (cfg, json) = parse_gpu_parity_args(&s(&[
            "gpu-parity",
            "--vram-sizes=64MiB,1GiB",
            "--runs",
            "2",
            "--columns",
            "native,warden",
            "--keep-cache",
            "--json=/tmp/out.json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.vram_sizes, [64 << 20, 1 << 30]);
        assert_eq!(cfg.runs, 2);
        assert_eq!(cfg.columns, ["native", "warden"]);
        assert!(!cfg.drop_cache);
        assert_eq!(json, Some(PathBuf::from("/tmp/out.json")));

        let (defaults, json) = parse_gpu_parity_args(&s(&["gpu-parity"])).unwrap().unwrap();
        assert_eq!(defaults, GpuParityConfig::default());
        assert_eq!(json, None);
        assert_eq!(parse_gpu_parity_args(&s(&["gpu-parity", "-h"])), Ok(None));

        let (clone, _) =
            parse_gpu_parity_args(&s(&["gpu-parity", "--columns", "warden", "--clone"]))
                .unwrap()
                .unwrap();
        assert!(clone.clone_live);

        let (stall, _) = parse_gpu_parity_args(&s(&[
            "gpu-parity",
            "--columns=warden",
            "--restore-fault",
            "stall-broker",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(stall.restore_fault, Some(RestoreFault::StallBroker));
        assert_eq!(stall.restore_fault_after, Duration::from_secs(30));
        assert_eq!(stall.restore_fault_reply_within, None);
        let (terminate, _) = parse_gpu_parity_args(&s(&[
            "gpu-parity",
            "--restore-fault-after",
            "7",
            "--restore-fault-reply-within",
            "12",
            "--restore-fault=terminate",
            "--columns=warden",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(terminate.restore_fault, Some(RestoreFault::Terminate));
        assert_eq!(terminate.restore_fault_after, Duration::from_secs(7));
        assert_eq!(
            terminate.restore_fault_reply_within,
            Some(Duration::from_secs(12))
        );

        for bad in [
            &["gpu-parity", "--columns", "kvm"][..],
            &["gpu-parity", "--runs", "0"],
            &["gpu-parity", "--json"],
            &["gpu-parity", "--json="],
            &["gpu-parity", "--keep-cache=1"],
            &["gpu-parity", "--columns=warden", "--clone=true"],
            &["gpu-parity", "--columns=warden", "--restore-fault=other"],
            &[
                "gpu-parity",
                "--columns=warden",
                "--restore-fault=terminate",
                "--restore-fault-after",
                "0",
            ],
            &["gpu-parity", "--columns=warden", "--restore-fault-after=30"],
            &[
                "gpu-parity",
                "--columns=warden",
                "--restore-fault-reply-within=1",
            ],
            &[
                "gpu-parity",
                "--columns=warden",
                "--restore-fault=terminate",
                "--restore-fault-reply-within=0",
            ],
            &[
                "gpu-parity",
                "--columns=warden",
                "--restore-fault=terminate",
                "--restore-fault-reply-within=1.5",
            ],
            &["gpu-parity", "--bogus"],
        ] {
            assert!(parse_gpu_parity_args(&s(bad)).is_err(), "{bad:?}");
        }
        for delay in ["--restore-fault-after=600", "--restore-fault-after=601"] {
            let err = parse_gpu_parity_args(&s(&[
                "gpu-parity",
                "--columns=warden",
                "--restore-fault=terminate",
                delay,
            ]))
            .unwrap_err();
            assert!(err.contains("less than 600 seconds"), "{err}");
        }
        for bad in [
            &["gpu-parity", "--restore-fault=terminate"][..],
            &[
                "gpu-parity",
                "--restore-fault=stall-broker",
                "--columns=native,warden",
            ],
        ] {
            assert_eq!(
                parse_gpu_parity_args(&s(bad)).unwrap_err(),
                "--restore-fault requires --columns to be exactly warden"
            );
        }
    }

    #[test]
    fn gpu_snapshot_runtime_error_exits_nonzero_even_with_allow_unavailable() {
        let mut cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 1,
            allow_unavailable: true,
            ..GpuSnapshotConfig::default()
        };
        let mut report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");
        cfg.self_test = false;

        // Pure unavailable (no runtime error) is excused by `--allow-unavailable`.
        report.live_snapshot_resume[0].unavailable_reason =
            Some("no NVIDIA GPU detected".to_owned());
        let (code_unavail, _) = evaluate_gpu_snapshot_exit_code(&report, &cfg, true);
        assert_eq!(code_unavail, 0);

        // A runtime error MUST fail invariants and exit non-zero even under `--allow-unavailable`.
        report.uvm_pre_lock_refusal.error = Some("broker exited early with status 1".to_owned());
        let (code_err, msgs) = evaluate_gpu_snapshot_exit_code(&report, &cfg, true);
        assert_eq!(code_err, 1);
        assert!(msgs.iter().any(|m| m.contains("invariant check failed")));
    }

    #[test]
    fn chatter_cli_parses_and_rejects_invalid_args() {
        let act = parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "1000"])).unwrap();
        let ChatterCliAction::Run(cfg) = act else {
            panic!("expected Run");
        };
        assert_eq!(cfg.bytes_per_sec, 1000);
        assert_eq!(cfg.seconds, None);
        assert_eq!(cfg.bytes, None);
        assert_eq!(cfg.body, ChatterBody::Mixed);
        assert_eq!(cfg.seed, 1);

        let act = parse_chatter_args(&s(&[
            "chatter",
            "--bytes-per-sec",
            "50000",
            "--seconds",
            "2.5",
            "--bytes",
            "4096",
            "--body",
            "traceback",
            "--seed",
            "99",
        ]))
        .unwrap();
        let ChatterCliAction::Run(cfg) = act else {
            panic!("expected Run");
        };
        assert_eq!(cfg.bytes_per_sec, 50_000);
        assert_eq!(cfg.seconds, Some(2.5));
        assert_eq!(cfg.bytes, Some(4096));
        assert_eq!(cfg.body, ChatterBody::Traceback);
        assert_eq!(cfg.seed, 99);

        assert_eq!(
            parse_chatter_args(&s(&["chatter", "--help"])).unwrap(),
            ChatterCliAction::Help
        );
        assert!(parse_chatter_args(&s(&["chatter"])).is_err());
        assert!(parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "0"])).is_err());
        assert!(
            parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "100", "--seconds", "0"]))
                .is_err()
        );
        assert!(
            parse_chatter_args(&s(&[
                "chatter",
                "--bytes-per-sec",
                "100",
                "--seconds",
                "1e20"
            ]))
            .is_err()
        );
        assert!(
            parse_chatter_args(&s(&[
                "chatter",
                "--bytes-per-sec",
                "100",
                "--seconds",
                "inf"
            ]))
            .is_err()
        );
        assert!(
            parse_chatter_args(&s(&[
                "chatter",
                "--bytes-per-sec",
                "100",
                "--seconds",
                "NaN"
            ]))
            .is_err()
        );
        assert!(
            parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "100", "--bytes", "0"])).is_err()
        );
        assert!(
            parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "100", "--body", "nope"]))
                .is_err()
        );
    }
}
