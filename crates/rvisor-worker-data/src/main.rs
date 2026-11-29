#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = rvisor_worker_data::run_data_relay_main(&args) {
        eprintln!("rvisor-worker-data: {err}");
        std::process::exit(1);
    }
}
