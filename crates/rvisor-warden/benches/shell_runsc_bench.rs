#![forbid(unsafe_code)]

//! Three-column (`native | runsc | rvisor`) start-up of stock Ubuntu `bash`.
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench shell_runsc_bench`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../tests/support/shell_runsc_bench.rs"]
mod bench;

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    bench::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    println!("shell_runsc_bench: Linux x86_64 only; skipped");
}
