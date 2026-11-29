#![forbid(unsafe_code)]

//! End-to-end live RTX 5090 `/dev/dxg` proxy benchmark (`#![forbid(unsafe_code)]`).
//!
//! Run on Linux with:
//! `cargo run --release -p rvisor-warden-gpu --example bench_dxg_proxy`

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-warden-gpu bench_dxg_proxy is only supported on Linux");
    std::process::exit(1);
}
