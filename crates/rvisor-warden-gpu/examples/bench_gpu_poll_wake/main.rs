#![forbid(unsafe_code)]

//! Wake latency of a guest blocked in `poll(nvidiactl, -1)`: from the host raising a
//! driver event to the guest's first instruction after `poll` returns, for the mock
//! driver (in-process notification) and for a real `rvisor-warden-gpuio` broker child
//! watching a socket-pair "device" (broker epoll latch -> `PollNotifier` pipe -> warden
//! thread -> guest wakeup -> `TakePollLatch`), alternating per round in one run.
//!
//! `cargo run --release -p rvisor-warden-gpu --example bench_gpu_poll_wake [iters] [rounds]`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../../tests/support/sandbox.rs"]
mod sandbox;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../../tests/support/socket_nvidia.rs"]
mod socket_nvidia;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    linux::run();
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("bench_gpu_poll_wake needs Linux x86-64 (ptrace guest)");
    std::process::exit(1);
}
