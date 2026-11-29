#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = rvisor_worker_switch::run_cli(&args) {
        eprintln!("rvisor-worker-switch error: {err}");
        std::process::exit(1);
    }
}
