//! Cross-process IPC transport benchmark for `rvisor-warden-gpuio`.
//!
//! Run on Linux with:
//! `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-warden-gpuio ipc_bench is only supported on Linux");
    std::process::exit(1);
}
