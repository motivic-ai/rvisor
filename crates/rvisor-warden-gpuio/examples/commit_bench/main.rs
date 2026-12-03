//! Client-observed CommitActive latency on an idle and a draining GPU broker.
//! Run on Linux with `cargo run --release -p rvisor-warden-gpuio --example commit_bench -- --raw`.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-warden-gpuio commit_bench is only supported on Linux");
    std::process::exit(1);
}
