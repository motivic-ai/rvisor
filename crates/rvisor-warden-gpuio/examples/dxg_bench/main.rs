//! Live `/dev/dxg` hardware benchmark comparing direct in-process `ioctl(2)`
//! against cross-process `rvisor-warden-gpuio` broker execution.
//!
//! Run on Linux with:
//! `cargo run --release -p rvisor-warden-gpuio --example dxg_bench`

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-warden-gpuio dxg_bench is only supported on Linux");
    std::process::exit(1);
}
