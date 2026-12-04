#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Unit tests for `shell_runsc_bench` statistics helpers.

#[path = "support/shell_runsc_bench.rs"]
#[allow(dead_code)]
mod bench;

#[test]
fn stats_pick_nearest_rank_p90() {
    let v: Vec<f64> = (1..=20).map(f64::from).collect();
    assert_eq!(bench::stats(&v), (1.0, 10.5, 18.0, 20.0));
    assert_eq!(bench::stats(&[5.0]), (5.0, 5.0, 5.0, 5.0));
}
