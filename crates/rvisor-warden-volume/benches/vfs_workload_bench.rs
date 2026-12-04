#![forbid(unsafe_code)]

//! Guest-VFS `VolumeFs` vs `ExtentFs` Workload Benchmark.
//!
//! Compares guest POSIX VFS syscalls (`open`, `write`, `pwrite`, `read`, `pread`,
//! `fstat`, `stat`, `mkdir`, `readdir`, `unlink`, `close`) through `rvisor_kernel_fs::Vfs`
//! side-by-side in the same invocation across 3 interleaved trials:
//!
//! - **Column A (`ExtentFs`):** Local ephemeral in-memory overlay (`ExtentFs::new_standalone`
//!   over an empty `MemoryImageSource`) mounted at `/mnt` inside `rvisor_kernel_fs::Vfs`.
//! - **Column B (`VolumeFs` Exclusive + dir-lease, `revalidate=false`):** `VolumeFs` backed by
//!   `SharedVolumeMount` (`VolumeFsyncMode::RemoteDurable`, root dir-lease) ->
//!   `RingVolumeTransport` (`RingPair`) -> `RingVolumePeer` (in-process metadata service) +
//!   durable content-addressed `LocalDirStore` (`rvisor-blob`).
//! - **Column C (`VolumeFs` Exclusive + dir-lease, `revalidate=true`):** Same stack with
//!   default `VolumeFsConfig` (`revalidate_dentries = true` for multi-client coherence).
//! - **Column D (`VolumeFs` unbatched, `revalidate=true`):** Same stack without a directory
//!   lease (per-op metadata RPCs + dentry revalidation).
//!
//! Run the 3-trial `--release` benchmark with:
//! ```sh
//! cargo bench -p rvisor-warden-volume --bench vfs_workload_bench
//! ```

#[path = "vfs_workload_bench/harness.rs"]
mod harness;

use std::time::Duration;

use rvisor_warden_volume::VolumeId;

use harness::{
    BenchColumn, DB_PAGES, GuestVfsEnv, run_small_file_unpack, run_sqlite_rollback_journal,
};

fn min_med_max_secs(samples: &[Duration]) -> (f64, f64, f64) {
    let mut vals: Vec<f64> = samples.iter().map(Duration::as_secs_f64).collect();
    vals.sort_by(|a, b| a.total_cmp(b));
    (vals[0], vals[vals.len() / 2], vals[vals.len() - 1])
}

fn median_usize(samples: &[usize]) -> usize {
    let mut vals = samples.to_vec();
    vals.sort_unstable();
    vals[vals.len() / 2]
}

// ---------------------------------------------------------------------------

fn bench_vfs_volumefs_vs_extentfs() {
    const TRIALS: usize = 3;
    const SQLITE_TXS: usize = 100;
    const TOP_DIRS: usize = 5;
    const SUB_DIRS_PER_TOP: usize = 5;
    const UNPACK_FILES: usize = 500;

    let mut sqlite_times: [Vec<Duration>; 4] = Default::default();
    let mut sqlite_rpcs: [Vec<usize>; 4] = Default::default();
    let mut unpack_times: [Vec<Duration>; 4] = Default::default();
    let mut unpack_rpcs: [Vec<usize>; 4] = Default::default();
    let mut verify_times: [Vec<Duration>; 4] = Default::default();
    let mut verify_rpcs: [Vec<usize>; 4] = Default::default();

    let mut next_vol_id: VolumeId = 9000;

    // Interleave trials across all columns on the same machine in one invocation.
    for _trial in 0..TRIALS {
        for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
            let env_sql = GuestVfsEnv::new(col, next_vol_id);
            next_vol_id += 1;
            let res = run_sqlite_rollback_journal(&env_sql, SQLITE_TXS);
            sqlite_times[idx].push(res.elapsed);
            sqlite_rpcs[idx].push(res.rpcs);
            drop(env_sql);

            let env_unpack = GuestVfsEnv::new(col, next_vol_id);
            next_vol_id += 1;
            let ures = run_small_file_unpack(&env_unpack, TOP_DIRS, SUB_DIRS_PER_TOP, UNPACK_FILES);
            unpack_times[idx].push(ures.unpack_elapsed);
            unpack_rpcs[idx].push(ures.unpack_rpcs);
            verify_times[idx].push(ures.verify_elapsed);
            verify_rpcs[idx].push(ures.verify_rpcs);
        }
    }

    println!();
    println!(
        "=================================================================================================="
    );
    println!("Guest-VFS Comparator: ExtentFs vs VolumeFs ({TRIALS} interleaved trials)");
    println!(
        "VolumeFs stack: Vfs -> VolumeFs -> SharedVolumeMount(RemoteDurable) -> RingVolumeTransport(RingPair) -> RingVolumePeer + LocalDirStore"
    );
    println!(
        "=================================================================================================="
    );

    println!(
        "\n--- Workload 1: SQLite Rollback-Journal Transactions (n={SQLITE_TXS} txs, {DB_PAGES}x4 KiB DB, DELETE journal) ---"
    );
    for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
        let (min_s, med_s, max_s) = min_med_max_secs(&sqlite_times[idx]);
        let us_per_tx = (med_s * 1_000_000.0) / SQLITE_TXS as f64;
        let txs_per_s = SQLITE_TXS as f64 / med_s;
        if col.is_volume() {
            let rpcs = median_usize(&sqlite_rpcs[idx]);
            let rpcs_per_tx = rpcs as f64 / SQLITE_TXS as f64;
            println!(
                "  {:<33} | med={med_s:7.4}s [{min_s:.4}..{max_s:.4}s] | {us_per_tx:8.1} us/tx | {txs_per_s:9.1} tx/s | rpcs={rpcs:5} ({rpcs_per_tx:.1}/tx)",
                col.label()
            );
        } else {
            println!(
                "  {:<33} | med={med_s:7.4}s [{min_s:.4}..{max_s:.4}s] | {us_per_tx:8.1} us/tx | {txs_per_s:9.1} tx/s | rpcs=    -",
                col.label()
            );
        }
    }

    let leaf_dirs = TOP_DIRS * SUB_DIRS_PER_TOP;
    println!(
        "\n--- Workload 2a: Small-File Unpack ({UNPACK_FILES} files x 512B..4KiB across {leaf_dirs} nested subdirs + sync_mount) ---"
    );
    for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
        let (min_s, med_s, max_s) = min_med_max_secs(&unpack_times[idx]);
        let med_ms = med_s * 1_000.0;
        let min_ms = min_s * 1_000.0;
        let max_ms = max_s * 1_000.0;
        let files_per_s = UNPACK_FILES as f64 / med_s;
        if col.is_volume() {
            let rpcs = median_usize(&unpack_rpcs[idx]);
            let rpcs_per_file = rpcs as f64 / UNPACK_FILES as f64;
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs={rpcs:5} ({rpcs_per_file:.2}/file)",
                col.label()
            );
        } else {
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs=    -",
                col.label()
            );
        }
    }

    println!(
        "\n--- Workload 2b: Recursive readdir + stat + Full Readback Verify ({UNPACK_FILES} files, {leaf_dirs} nested subdirs) ---"
    );
    for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
        let (min_s, med_s, max_s) = min_med_max_secs(&verify_times[idx]);
        let med_ms = med_s * 1_000.0;
        let min_ms = min_s * 1_000.0;
        let max_ms = max_s * 1_000.0;
        let files_per_s = UNPACK_FILES as f64 / med_s;
        if col.is_volume() {
            let rpcs = median_usize(&verify_rpcs[idx]);
            let rpcs_per_file = rpcs as f64 / UNPACK_FILES as f64;
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs={rpcs:5} ({rpcs_per_file:.2}/file)",
                col.label()
            );
        } else {
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs=    -",
                col.label()
            );
        }
    }
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let name = "bench_vfs_volumefs_vs_extentfs";
    if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
        bench_vfs_volumefs_vs_extentfs();
    } else {
        eprintln!("no benchmarks matched filters: {filters:?}");
    }
}
