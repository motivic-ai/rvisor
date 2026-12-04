#![forbid(unsafe_code)]

//! NVMe durability microbenchmark for `rvisor-infra-volume`.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench nvme_durability_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/nvme_durability_harness.rs"]
mod harness;

use harness::*;

fn nvme_durability_bench() {
    let dir = BenchDir::new("rvisor-nvme-bench");
    println!("=== rvisor-infra-volume NVMe Durability Microbench ===");
    println!(
        "CONFIG bench_dir={} source={} trials={} warmup_ops={} wal_ops={} blob_ops={} raw_ops={}",
        dir.path().display(),
        dir.source,
        TRIALS,
        WARMUP_OPS,
        WAL_OPS_PER_TRIAL,
        BLOB_OPS_PER_TRIAL,
        RAW_OPS_PER_TRIAL,
    );
    println!();

    let mut summary = Vec::new();

    // (a) LocalWalVolumeLog::append per-entry sync_data latency (512 B, 4 KiB).
    for &(label, size) in &[("wal_append_512B", 512usize), ("wal_append_4KiB", 4096)] {
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{label}-t{t}"));
            let stats = bench_wal_append_trial(&trial_dir, size, WARMUP_OPS, WAL_OPS_PER_TRIAL, t);
            print_trial_line(label, t, &stats, false);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: format!("LocalWalVolumeLog::append ({size} B)"),
            trials,
            show_mib: false,
        });
    }

    // (b) LocalDirStore::put_data (write + rename) vs explicit durable (write + sync_data + rename + dir.sync_all).
    for &(size_label, size) in &[
        ("4KiB", 4 * 1024usize),
        ("64KiB", 64 * 1024),
        ("256KiB", 256 * 1024),
    ] {
        let mut unsynced_trials = Vec::with_capacity(TRIALS);
        let mut durable_trials = Vec::with_capacity(TRIALS);
        let unsynced_case = format!("local_dir_store_put_{size_label}");
        let durable_case = format!("durable_put_sync_{size_label}");

        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("blob-{size_label}-t{t}"));
            let (unsynced, durable) =
                bench_local_dir_store_trial(&trial_dir, size, WARMUP_OPS, BLOB_OPS_PER_TRIAL, t);
            print_trial_line(&unsynced_case, t, &unsynced, true);
            print_trial_line(&durable_case, t, &durable, true);
            unsynced_trials.push(unsynced);
            durable_trials.push(durable);
        }

        summary.push(SummaryRow {
            label: format!("LocalDirStore::put_data ({size_label}, unsync)"),
            trials: unsynced_trials,
            show_mib: true,
        });
        summary.push(SummaryRow {
            label: format!("Durable put_data ({size_label}, sync+dir)"),
            trials: durable_trials,
            show_mib: true,
        });
    }

    // (c) Raw fsync + rename + parent-dir sync_all hardware floor (4 KiB).
    {
        let label = "raw_fsync_rename_dirsync_4KiB";
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{label}-t{t}"));
            let stats =
                bench_raw_fsync_rename_trial(&trial_dir, 4096, WARMUP_OPS, RAW_OPS_PER_TRIAL, t);
            print_trial_line(label, t, &stats, false);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: "Raw fsync+rename+dir_sync (4 KiB floor)".to_string(),
            trials,
            show_mib: false,
        });
    }

    print_summary_table(&summary);
}

fn main() {
    nvme_durability_bench();
}
