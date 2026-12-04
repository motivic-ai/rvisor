#![forbid(unsafe_code)]

//! NVMe durability microbenchmark for `ManifestRegistry` atomic checksummed state-file
//! persistence (`write + sync_all + rename + dir.sync_all`, `docs/roadmap/storage.md`,
//! `#139`, `#229`).
//!
//! Set `RVISOR_NVME_BENCH_DIR` to an absolute path on a local NVMe mount when running on a
//! rented NVMe VM; otherwise defaults to `std::env::temp_dir()`. Every run creates a unique
//! subdirectory keyed by PID and an atomic counter and removes it on drop.
//!
//! Run the release benchmark with:
//! ```text
//! RVISOR_NVME_BENCH_DIR=/mnt/nvme \
//!   cargo bench -p rvisor-infra-registry --bench registry_durability_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/registry_durability.rs"]
mod registry_durability;

use registry_durability::{
    BenchDir, SummaryRow, bench_register_snapshot_trial, bench_register_template_trial,
    bench_upgrade_template_trial, print_summary_table, print_trial_line,
};

const TRIALS: usize = 3;
const WARMUP_OPS: usize = 5;
const COMMIT_OPS_PER_TRIAL: usize = 50;

fn registry_durability_bench() {
    let dir = BenchDir::new("rvisor-registry-bench");
    println!("=== rvisor-infra-registry ManifestRegistry Durability Microbench ===");
    println!(
        "CONFIG bench_dir={} source={} trials={} warmup_ops={} commit_ops={}",
        dir.path().display(),
        dir.source,
        TRIALS,
        WARMUP_OPS,
        COMMIT_OPS_PER_TRIAL,
    );
    println!();

    let mut summary = Vec::new();

    // (a) ManifestRegistry::register_snapshot at 10, 100, and 1,000 existing snapshot entries.
    for &existing in &[10usize, 100, 1_000] {
        let case = format!("register_snapshot_existing_{existing}");
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{case}-t{t}"));
            let stats = bench_register_snapshot_trial(
                &trial_dir,
                existing,
                WARMUP_OPS,
                COMMIT_OPS_PER_TRIAL,
                t,
            );
            print_trial_line(&case, t, &stats);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: format!("register_snapshot ({existing} existing)"),
            trials,
        });
    }

    // (b) ManifestRegistry::register_template durable commit latency.
    {
        let case = "register_template";
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{case}-t{t}"));
            let stats =
                bench_register_template_trial(&trial_dir, WARMUP_OPS, COMMIT_OPS_PER_TRIAL, t);
            print_trial_line(case, t, &stats);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: "register_template (durable commit)".to_string(),
            trials,
        });
    }

    // (c) ManifestRegistry::upgrade_template durable commit latency.
    {
        let case = "upgrade_template";
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{case}-t{t}"));
            let stats =
                bench_upgrade_template_trial(&trial_dir, WARMUP_OPS, COMMIT_OPS_PER_TRIAL, t);
            print_trial_line(case, t, &stats);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: "upgrade_template (U8 epoch commit)".to_string(),
            trials,
        });
    }

    print_summary_table(&summary);
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();

    let benches: &[(&str, fn())] = &[("registry_durability_bench", registry_durability_bench)];

    let mut ran = 0usize;
    for &(name, func) in benches {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            println!("=== running {name} ===");
            func();
            ran += 1;
        }
    }
    if ran == 0 {
        eprintln!(
            "no benchmarks matched filter(s) {filters:?}; available: {:?}",
            benches.iter().map(|(name, _)| *name).collect::<Vec<_>>()
        );
        std::process::exit(1);
    }
}
