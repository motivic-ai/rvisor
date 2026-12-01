#![forbid(unsafe_code)]

fn main() {
    std::process::exit(rvisor_warden_gpuio::checkpoint_helper::run_main(
        std::env::args_os().skip(1),
    ));
}
