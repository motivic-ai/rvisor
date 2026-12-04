#![forbid(unsafe_code)]

//! Reproducible 3-column (`native | runsc | rvisor`) live guest cold-start,
//! snapshot, and lazy-restore benchmark suite for `rvisor-warden`.
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench snapshot_runsc_bench`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../tests/support/snapshot_runsc_bench.rs"]
mod bench;

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    bench::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    println!("snapshot_runsc_bench: Linux x86_64 only; skipped");
}
