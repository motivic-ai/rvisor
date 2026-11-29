#![forbid(unsafe_code)]

use std::env;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Err(err) = rvisor_conformance::cli::run_cli(&args) {
        eprintln!("rvisor-conformance error: {err}");
        std::process::exit(1);
    }
}
