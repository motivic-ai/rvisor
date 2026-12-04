#![forbid(unsafe_code)]

//! NVMe durability microbenchmark smoke test.
//!
//! For the full `--release` durability benchmark, run:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench nvme_durability_bench
//! ```

#[allow(dead_code)]
#[path = "support/nvme_durability_harness.rs"]
mod harness;

use harness::*;

/// Fast default smoke test exercising all three durability benchmark helpers so default CI
/// prevents bitrot without spending seconds on fsync loops.
#[test]
fn nvme_durability_bench_smoke() {
    let dir = BenchDir::new("rvisor-nvme-smoke");

    let wal_stats = bench_wal_append_trial(&dir.path().join("wal-512"), 512, 1, 3, 0);
    assert_eq!(wal_stats.ops, 3);
    assert!(wal_stats.ops_per_sec > 0.0);

    let (unsynced, durable) =
        bench_local_dir_store_trial(&dir.path().join("blob-4k"), 4096, 1, 3, 0);
    assert_eq!(unsynced.ops, 3);
    assert_eq!(durable.ops, 3);
    assert!(unsynced.mib_per_sec > 0.0);
    assert!(durable.mib_per_sec > 0.0);

    let raw_stats = bench_raw_fsync_rename_trial(&dir.path().join("raw-4k"), 4096, 1, 3, 0);
    assert_eq!(raw_stats.ops, 3);
    assert!(raw_stats.ops_per_sec > 0.0);
}
