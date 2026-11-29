//! Real-broker ioctl latency benchmark for struct-embedded FD patches.
//!
//! Run on Linux with:
//! `cargo run --release -p rvisor-warden-gpuio --example patch_bench -- --rounds 3`

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-warden-gpuio patch_bench is only supported on Linux");
    std::process::exit(1);
}
