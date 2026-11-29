#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = rvisor_worker_pager::run_pager_main(&args) {
        eprintln!("rvisor-worker-pager: {err}");
        std::process::exit(1);
    }
}
