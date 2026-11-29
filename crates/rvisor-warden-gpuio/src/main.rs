//! Standalone `rvisor-warden-gpuio` per-sandbox GPU device broker binary.

fn main() {
    let code = rvisor_warden_gpuio::run_broker_cli(std::env::args().skip(1));
    std::process::exit(code);
}
