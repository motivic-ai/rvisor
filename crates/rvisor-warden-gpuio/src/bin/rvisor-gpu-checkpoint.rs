#![forbid(unsafe_code)]

fn main() {
    std::process::exit(rvisor_warden_gpuio::checkpoint_helper::run_cli(
        std::env::args().skip(1),
    ));
}
