#![forbid(unsafe_code)]

//! Per-ioctl cost of the guest `/dev/dxg` path (guest trap -> kernel-sys `ioctl` ->
//! kernel-fs seam -> `DxgProxy` -> `rvisor-warden-gpuio` broker -> host `/dev/dxg`)
//! against the host-side `DxgProxy` call on the same proxy and broker, in one run.
//!
//! `cargo run --release -p rvisor-warden-gpu --example bench_gpu_chardev [iters] [rounds]`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../../tests/support/sandbox.rs"]
mod sandbox;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    linux::run();
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("bench_gpu_chardev needs Linux x86-64 (ptrace guest) and /dev/dxg");
    std::process::exit(1);
}
