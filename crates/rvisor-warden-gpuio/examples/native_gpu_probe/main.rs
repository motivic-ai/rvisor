//! Native NVIDIA confirmation probe: broker hop latency of a real RM control,
//! cross-process `mmap` of an RM-mapped device descriptor, and UVM process binding.
//!
//! Run on a native NVIDIA Linux host, normally through
//! `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh`:
//! `cargo run --release -p rvisor-warden-gpuio --example native_gpu_probe [-- --self-test]`

#[cfg(target_os = "linux")]
mod abi;
#[cfg(target_os = "linux")]
mod hop;
#[cfg(target_os = "linux")]
mod issuer;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod nv;
#[cfg(target_os = "linux")]
mod share;
#[cfg(target_os = "linux")]
mod sys;

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("native_gpu_probe is only supported on Linux");
    std::process::exit(1);
}
