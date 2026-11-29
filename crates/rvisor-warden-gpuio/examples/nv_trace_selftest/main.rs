//! Issues real-layout NVIDIA ioctls at stand-in device paths so the trace recorder
//! (`crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c`) can be exercised without
//! a GPU: `nv_trace_selftest CTL_PATH GPU_PATH UVM_PATH`. Every ioctl is expected to fail.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("nv_trace_selftest is only supported on Linux");
    std::process::exit(1);
}
