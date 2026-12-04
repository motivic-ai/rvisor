#![forbid(unsafe_code)]

//! CLI helper binary for processes running inside an rvisor sandbox.

mod cli;

use std::env;
use std::process;

use cli::CliError;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match cli::run(&args) {
        Ok(()) => {}
        Err(CliError::Usage(msg)) => {
            eprintln!("error: {msg}");
            eprintln!("run `rvisor-guest --help` for usage");
            process::exit(2);
        }
        Err(CliError::Guest(err)) => {
            eprintln!("error: {err}");
            process::exit(1);
        }
    }
}
