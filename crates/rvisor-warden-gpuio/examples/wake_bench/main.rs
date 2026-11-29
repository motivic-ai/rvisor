//! One-way cross-process wakeup latency of the candidate broker-to-warden readiness
//! signals: a waiter process blocked in `read` on a pipe (what `PollNotifier` uses), in
//! `read` on an `eventfd`, or in `FUTEX_WAIT` on a shared-memory word, woken by the other
//! process. Measured from just before the signal to the waiter's return (`CLOCK_MONOTONIC`).
//!
//! `cargo run --release -p rvisor-warden-gpuio --example wake_bench [iters] [rounds]`

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("wake_bench needs Linux (eventfd, cross-process futex)");
    std::process::exit(1);
}
