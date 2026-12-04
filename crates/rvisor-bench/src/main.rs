#![forbid(unsafe_code)]

mod cli;

use std::env;
use std::process;

use cli::{
    cmd_chatter, cmd_create, cmd_cutover, cmd_drain, cmd_gpu, cmd_gpu_parity, cmd_gpu_snapshot,
    cmd_join, cmd_loadgen, cmd_null_worker, cmd_runtime, cmd_snapshot, cmd_workloads, print_usage,
};
use rvisor_bench::{run_exec_blue_helper, run_exec_green_helper, run_scm_green_helper};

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
