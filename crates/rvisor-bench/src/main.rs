#![forbid(unsafe_code)]

use std::env;
use std::process;

use rvisor_bench::{JoinReport, JoinTarget};

fn print_usage() {
    eprintln!(
        "Usage: rvisor-bench <subcommand> [options]\n\n\
         Subcommands:\n\
         \x20 list                      List available benchmarks and scoreboards\n\
         \x20 join [--ssh <target>] [--json]\n\
         \x20                           Run the worker join scoreboard\n\
         \x20 null-worker [args...]     Run the protocol null worker (package N5)\n\
         \x20 loadgen [args...]         Run the control-plane load generator (package N5)"
    );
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
                "null-worker  Null worker speaking rvisor-protocol (package N5, unimplemented)"
            );
            println!("loadgen      Control-plane load generator (package N5, unimplemented)");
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
                        i += 1;
                        let Some(host) = args.get(i) else {
                            eprintln!("error: --ssh requires a target argument");
                            process::exit(2);
                        };
                        target = JoinTarget::Ssh(host.clone());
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
        "null-worker" => {
            eprintln!("rvisor-bench null-worker: not yet implemented (package N5)");
            process::exit(1);
        }
        "loadgen" => {
            eprintln!("rvisor-bench loadgen: not yet implemented (package N5)");
            process::exit(1);
        }
        "-h" | "--help" | "help" => print_usage(),
        other => {
            eprintln!("error: unknown benchmark `{other}`");
            print_usage();
            process::exit(2);
        }
    }
}
