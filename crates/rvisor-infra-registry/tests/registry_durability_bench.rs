#![forbid(unsafe_code)]

//! Smoke test for `ManifestRegistry` durability benchmark helpers.
//!
//! The full NVMe durability microbenchmark lives in `benches/registry_durability_bench.rs`:
//! ```text
//! RVISOR_NVME_BENCH_DIR=/mnt/nvme \
//!   cargo bench -p rvisor-infra-registry --bench registry_durability_bench
//! ```

#[allow(dead_code)]
#[path = "support/registry_durability.rs"]
mod registry_durability;

use registry_durability::{
    BenchDir, bench_register_snapshot_trial, bench_register_template_trial,
    bench_upgrade_template_trial,
};

/// Fast default smoke test exercising all `ManifestRegistry` durability benchmark helpers
/// so default CI prevents bitrot without spending seconds on fsync loops.
#[test]
fn registry_durability_bench_smoke() {
    let dir = BenchDir::new("rvisor-registry-smoke");

    let snap_stats = bench_register_snapshot_trial(&dir.path().join("snap-10"), 10, 1, 3, 0);
    assert_eq!(snap_stats.ops, 3);
    assert!(snap_stats.state_bytes > 0);
    assert!(snap_stats.ops_per_sec > 0.0);

    let reg_tmpl = bench_register_template_trial(&dir.path().join("reg-tmpl"), 1, 3, 0);
    assert_eq!(reg_tmpl.ops, 3);
    assert!(reg_tmpl.state_bytes > 0);

    let upg_tmpl = bench_upgrade_template_trial(&dir.path().join("upg-tmpl"), 1, 3, 0);
    assert_eq!(upg_tmpl.ops, 3);
    assert!(upg_tmpl.state_bytes > 0);
}
