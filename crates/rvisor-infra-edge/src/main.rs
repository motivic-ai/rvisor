#![forbid(unsafe_code)]

use std::env;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Err(err) = rvisor_infra_edge::run_cli(&args) {
        eprintln!("rvisor-infra-edge error: {err}");
        std::process::exit(1);
    }
}
