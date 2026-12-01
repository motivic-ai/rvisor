#![forbid(unsafe_code)]

//! Remote CUDA checkpoint callee process serving `"RVGC"` v1 over a Unix socket.
//!
//! Runs beside the target CUDA process (in a guest, microVM, or helper process)
//! and executes `cuCheckpointProcess*` operations on behalf of
//! `RemoteCudaCheckpointDriver`.
//!
//! Usage on Linux:
//! ```text
//! cargo run -p rvisor-warden-gpuio --example cuda_checkpoint_callee -- --self-test
//! cargo run -p rvisor-warden-gpuio --example cuda_checkpoint_callee -- \
//!     --socket /path/to/ckpt.sock [--scripted] [--once]
//! ```

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("cuda_checkpoint_callee is only supported on Linux");
    std::process::exit(1);
}
