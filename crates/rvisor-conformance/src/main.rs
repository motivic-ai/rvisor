#![forbid(unsafe_code)]

use std::env;

fn main() {
    let filter = env::args().nth(1);
    match filter {
        Some(test) => {
            eprintln!(
                "rvisor-conformance: conformance suite not yet populated (requested `{test}`).\n\
                 For G1 end-to-end integration acceptance, run: cargo xtask linux-test rvisor-conformance acceptance_i1"
            );
        }
        None => {
            eprintln!(
                "rvisor-conformance: conformance suite not yet populated (arrives in M2 W4).\n\
                 For G1 end-to-end integration acceptance, run: cargo xtask linux-test rvisor-conformance acceptance_i1"
            );
        }
    }
    std::process::exit(1);
}
