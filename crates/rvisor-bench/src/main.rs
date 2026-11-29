#![forbid(unsafe_code)]

use std::env;
use std::process;
use std::time::Duration;

use rvisor_bench::{
    JoinReport, JoinTarget, LoadgenConfig, LoadgenTier, NullWorkerConfig, run_loadgen,
    run_null_worker,
};

fn print_usage() {
    eprintln!(
        "Usage: rvisor-bench <subcommand> [options]\n\n\
         Subcommands:\n\
         \x20 list                      List available benchmarks and scoreboards\n\
         \x20 join [--ssh <target>] [--json]\n\
         \x20                           Run the worker join scoreboard\n\
         \x20 null-worker [options]     Run the protocol null worker (package N5)\n\
         \x20 loadgen [options]         Run the control-plane load generator (package N5)"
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
         \x20 --tier <general|spot>        Job tier (default: general)\n\
         \x20 --json                       Emit compact JSON report"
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

    if let Err(e) = run_null_worker(cfg) {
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
            println!("null-worker  Protocol null worker speaking rvisor-protocol (package N5)");
            println!("loadgen      Concurrent control-plane load generator (package N5)");
        }
        "join" => {
            let mut target = JoinTarget::Local;
            let mut json = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" => json = true,
                    "--local" => target = JoinTarget::Local,
                    "--ssh" => {
                        let host = next_arg(&args, &mut i, "--ssh");
                        target = JoinTarget::Ssh(host.to_owned());
                    }
                    other => {
                        eprintln!("error: unknown `join` option: {other}");
                        process::exit(2);
                    }
                }
                i += 1;
            }
            let report = JoinReport::unimplemented_skeleton(target);
            if json {
                println!("{}", report.format_json());
            } else {
                print!("{}", report.format_table());
            }
        }
        "null-worker" => cmd_null_worker(&args),
        "loadgen" => cmd_loadgen(&args),
        "-h" | "--help" | "help" => print_usage(),
        other => {
            eprintln!("error: unknown benchmark `{other}`");
            print_usage();
            process::exit(2);
        }
    }
}
