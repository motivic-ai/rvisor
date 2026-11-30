#![forbid(unsafe_code)]

//! Benchmark comparing direct `libcuda.so.1` `cuCheckpointProcess*` FFI
//! ([`rvisor_warden_gpu::cuda_checkpoint::LibcudaCheckpointDriver`]) against
//! the `cuda-checkpoint` CLI subprocess driver
//! ([`rvisor_warden_gpu::cuda_checkpoint::CudaCheckpointCliDriver`]).
//!
//! Usage on Linux:
//! ```text
//! cargo run --release -p rvisor-warden-gpu --example bench_cuda_checkpoint -- \
//!     --pid <pid> [--cycles 3] [--timeout-ms 5000] [--cli-path /usr/local/bin/cuda-checkpoint]
//! cargo run -p rvisor-warden-gpu --example bench_cuda_checkpoint -- --self-test
//! ```

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("bench_cuda_checkpoint is only supported on Linux");
    std::process::exit(1);
}
