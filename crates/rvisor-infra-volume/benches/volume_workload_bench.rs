#![forbid(unsafe_code)]

//! End-to-End Shared Volume Workload Comparator Benchmark.
//!
//! Exercises the full shipping shared-volume stack end-to-end:
//! `SharedVolumeMount` (`rvisor-warden-volume`)
//!   -> `RingVolumeTransport` (`rvisor-ring::RingPair`)
//!   -> `SocketVolumeRelayBackend` (`rvisor-worker-pager`)
//!   -> real TCP `VolumeServer` (`rvisor-infra-volume`)
//!   -> `VolumeService` backed by `LocalWalVolumeLog` + `LocalDirStore` (`rvisor-blob`)
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench volume_workload_bench
//! ```
//!
//! Set `RVISOR_NFS_BENCH_DIR=/path/to/nfs/mount` to enable the optional NFS column;
//! when unset, the NFS column is reported as `skipped (RVISOR_NFS_BENCH_DIR unset)`.

#[allow(dead_code)]
#[path = "../tests/support/workload_harness.rs"]
mod harness;

use std::path::PathBuf;
use std::time::Duration;

use rvisor_infra_volume::ROOT_INODE;
use rvisor_warden_volume::{DirLeaseConfig, OpenFlags, VolumeFsyncMode};

use harness::*;

fn median_min_max(values: &[f64]) -> (f64, f64, f64) {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted[sorted.len() / 2];
    (mid, sorted[0], sorted[sorted.len() - 1])
}

fn bench_shared_volume_vs_local_posix() {
    const TRIALS: usize = 3;
    let sqlite_txs: usize = if cfg!(debug_assertions) { 20 } else { 200 };
    let sqlite_db_pages: usize = 16;
    let unpack_dirs: usize = 20;
    let unpack_files_per_dir: usize = if cfg!(debug_assertions) { 10 } else { 50 }; // 1,000 files in release
    let unpack_total_files = unpack_dirs * unpack_files_per_dir;
    let unpack_file_size: usize = 2048;
    let handoff_rounds: usize = if cfg!(debug_assertions) { 10 } else { 50 };

    let nfs_dir: Option<PathBuf> = std::env::var_os("RVISOR_NFS_BENCH_DIR").map(PathBuf::from);

    // Per-trial metrics vectors (seconds for W1 & W2; (p50_us, p95_us, max_us) for W3).
    let mut w1_posix_fsync = Vec::with_capacity(TRIALS);
    let mut w1_posix_nofsync = Vec::with_capacity(TRIALS);
    let mut w1_sv_excl = Vec::with_capacity(TRIALS);
    let mut w1_sv_excl_rpcs = Vec::with_capacity(TRIALS);
    let mut w1_sv_sw = Vec::with_capacity(TRIALS);
    let mut w1_sv_sw_rpcs = Vec::with_capacity(TRIALS);
    let mut w1_nfs = Vec::with_capacity(TRIALS);

    let mut w2_posix_fsync = Vec::with_capacity(TRIALS);
    let mut w2_posix_nofsync = Vec::with_capacity(TRIALS);
    let mut w2_sv_batched = Vec::with_capacity(TRIALS);
    let mut w2_sv_batched_rpcs = Vec::with_capacity(TRIALS);
    let mut w2_sv_unbatched = Vec::with_capacity(TRIALS);
    let mut w2_sv_unbatched_rpcs = Vec::with_capacity(TRIALS);
    let mut w2_nfs = Vec::with_capacity(TRIALS);

    let mut w3_posix_fsync: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_posix_nofsync: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_sv_c2o: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_sv_recall: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_nfs: Vec<LatencyStats> = Vec::with_capacity(TRIALS);

    for trial in 0..TRIALS {
        let dir_cfg = DirLeaseConfig {
            reserved_ino_count: 2048,
            max_batch_ops: 256,
            max_batch_age: Duration::from_secs(30),
        };

        // --- Workload 1: SQLite rollback-journal transactions ---
        {
            let tmp_f = TempDir::new(&format!("w1-posix-fsync-t{trial}"));
            w1_posix_fsync.push(
                run_sqlite_rollback_txs_posix(tmp_f.path(), sqlite_txs, sqlite_db_pages, true)
                    .as_secs_f64(),
            );

            let tmp_nf = TempDir::new(&format!("w1-posix-nofsync-t{trial}"));
            w1_posix_nofsync.push(
                run_sqlite_rollback_txs_posix(tmp_nf.path(), sqlite_txs, sqlite_db_pages, false)
                    .as_secs_f64(),
            );

            // SharedVolume (Exclusive + dir-lease)
            let h_ex = FullStackHarness::new(&format!("w1-sv-excl-t{trial}"), 8100 + trial as u64);
            let c_ex = h_ex.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let d_ex = c_ex
                .mount
                .mkdir(ROOT_INODE, "db", 0o755, 0, 0)
                .unwrap()
                .inode;
            let f_ex = c_ex
                .mount
                .create(d_ex, "app.db", 0o644, 0, 0)
                .unwrap()
                .inode;
            let ep_ex = c_ex.mount.acquire_dir_lease(d_ex).unwrap();
            let (el_ex, rpcs_ex, _) = run_sqlite_rollback_txs_shared_volume(
                &c_ex,
                d_ex,
                f_ex,
                OpenFlags::EXCLUSIVE_WRITE,
                sqlite_txs,
                sqlite_db_pages,
            );
            c_ex.mount.handle_dir_recall(d_ex, ep_ex).unwrap();
            w1_sv_excl.push(el_ex.as_secs_f64());
            w1_sv_excl_rpcs.push(rpcs_ex);

            // SharedVolume (SharedWrite / unbatched, 2-client contention)
            let h_sw = FullStackHarness::new(&format!("w1-sv-sw-t{trial}"), 8200 + trial as u64);
            let c_sw1 = h_sw.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let c_sw2 = h_sw.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let d_sw = c_sw1
                .mount
                .mkdir(ROOT_INODE, "db", 0o755, 0, 0)
                .unwrap()
                .inode;
            let f_sw = c_sw1
                .mount
                .create(d_sw, "app.db", 0o644, 0, 0)
                .unwrap()
                .inode;
            // Client 2 holds a concurrent SharedWrite open so Client 1 operates in SharedWrite mode.
            let h_peer = c_sw2.mount.open(f_sw, OpenFlags::SHARED_WRITE).unwrap();
            let (el_sw, rpcs_sw, _) = run_sqlite_rollback_txs_shared_volume(
                &c_sw1,
                d_sw,
                f_sw,
                OpenFlags::SHARED_WRITE,
                sqlite_txs,
                sqlite_db_pages,
            );
            c_sw2.mount.close(h_peer).unwrap();
            w1_sv_sw.push(el_sw.as_secs_f64());
            w1_sv_sw_rpcs.push(rpcs_sw);

            if let Some(ref nfs_root) = nfs_dir {
                let tmp_nfs = TempDir::under(nfs_root, &format!("w1-nfs-t{trial}"));
                w1_nfs.push(
                    run_sqlite_rollback_txs_posix(
                        tmp_nfs.path(),
                        sqlite_txs,
                        sqlite_db_pages,
                        true,
                    )
                    .as_secs_f64(),
                );
            }
        }

        // --- Workload 2: Small-file tree unpack (20 dirs x 50 files x 2 KiB = 1,000 files) ---
        {
            let tmp_f = TempDir::new(&format!("w2-posix-fsync-t{trial}"));
            w2_posix_fsync.push(
                run_unpack_posix(
                    tmp_f.path(),
                    unpack_dirs,
                    unpack_files_per_dir,
                    unpack_file_size,
                    true,
                )
                .as_secs_f64(),
            );

            let tmp_nf = TempDir::new(&format!("w2-posix-nofsync-t{trial}"));
            w2_posix_nofsync.push(
                run_unpack_posix(
                    tmp_nf.path(),
                    unpack_dirs,
                    unpack_files_per_dir,
                    unpack_file_size,
                    false,
                )
                .as_secs_f64(),
            );

            let h_b =
                FullStackHarness::new(&format!("w2-sv-batched-t{trial}"), 8300 + trial as u64);
            let c_b = h_b.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let root_b = c_b
                .mount
                .mkdir(ROOT_INODE, "tree", 0o755, 0, 0)
                .unwrap()
                .inode;
            let (el_b, rpcs_b) = run_unpack_shared_volume(
                &c_b,
                root_b,
                unpack_dirs,
                unpack_files_per_dir,
                unpack_file_size,
                true,
                OpenFlags::EXCLUSIVE_WRITE,
            );
            w2_sv_batched.push(el_b.as_secs_f64());
            w2_sv_batched_rpcs.push(rpcs_b);

            let h_u =
                FullStackHarness::new(&format!("w2-sv-unbatched-t{trial}"), 8400 + trial as u64);
            let c_u = h_u.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let root_u = c_u
                .mount
                .mkdir(ROOT_INODE, "tree", 0o755, 0, 0)
                .unwrap()
                .inode;
            let (el_u, rpcs_u) = run_unpack_shared_volume(
                &c_u,
                root_u,
                unpack_dirs,
                unpack_files_per_dir,
                unpack_file_size,
                false,
                OpenFlags::SHARED_WRITE,
            );
            w2_sv_unbatched.push(el_u.as_secs_f64());
            w2_sv_unbatched_rpcs.push(rpcs_u);

            if let Some(ref nfs_root) = nfs_dir {
                let tmp_nfs = TempDir::under(nfs_root, &format!("w2-nfs-t{trial}"));
                w2_nfs.push(
                    run_unpack_posix(
                        tmp_nfs.path(),
                        unpack_dirs,
                        unpack_files_per_dir,
                        unpack_file_size,
                        true,
                    )
                    .as_secs_f64(),
                );
            }
        }

        // --- Workload 3: Close-to-open cross-client handoff latency (50 rounds x 4 KiB) ---
        {
            let tmp_f = TempDir::new(&format!("w3-posix-fsync-t{trial}"));
            w3_posix_fsync.push(run_handoff_posix(tmp_f.path(), handoff_rounds, true));

            let tmp_nf = TempDir::new(&format!("w3-posix-nofsync-t{trial}"));
            w3_posix_nofsync.push(run_handoff_posix(tmp_nf.path(), handoff_rounds, false));

            let h_c2o = FullStackHarness::new(&format!("w3-sv-c2o-t{trial}"), 8500 + trial as u64);
            let ca = h_c2o.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let cb = h_c2o.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let f_c2o = ca
                .mount
                .create(ROOT_INODE, "handoff.bin", 0o644, 0, 0)
                .unwrap()
                .inode;
            w3_sv_c2o.push(run_handoff_shared_volume_close_to_open(
                &ca,
                &cb,
                f_c2o,
                handoff_rounds,
            ));

            let f_rec = ca
                .mount
                .create(ROOT_INODE, "recall.bin", 0o644, 0, 0)
                .unwrap()
                .inode;
            w3_sv_recall.push(run_handoff_shared_volume_active_recall(
                &ca,
                &cb,
                f_rec,
                handoff_rounds,
            ));

            if let Some(ref nfs_root) = nfs_dir {
                let tmp_nfs = TempDir::under(nfs_root, &format!("w3-nfs-t{trial}"));
                w3_nfs.push(run_handoff_posix(tmp_nfs.path(), handoff_rounds, true));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Print Structured Comparator Tables (3 trials, median + min-max spread)
    // -----------------------------------------------------------------------
    println!(
        "\n=========================================================================================="
    );
    println!("M9 V7 End-to-End Shared Volume Stack Comparator ({TRIALS} interleaved trials)");
    println!(
        "Stack: SharedVolumeMount -> RingVolumeTransport -> SocketVolumeRelayBackend -> TCP VolumeServer(LocalWalVolumeLog + LocalDirStore)"
    );
    println!(
        "=========================================================================================="
    );

    println!(
        "\n--- Workload 1: SQLite Rollback-Journal Transactions (n={sqlite_txs} txs, 4 KiB page + 4 KiB journal + lock cycle + fsync + unlink) ---"
    );
    let print_w1 = |label: &str, secs: &[f64], rpcs: Option<&[usize]>| {
        let (med, min, max) = median_min_max(secs);
        let med_tx_s = sqlite_txs as f64 / med;
        let med_ms_tx = (med * 1_000.0) / sqlite_txs as f64;
        let rpc_str = match rpcs {
            Some(r) => format!(
                "rpcs={:5} ({:.1}/tx)",
                r[0],
                r[0] as f64 / sqlite_txs as f64
            ),
            None => "rpcs=    -".to_string(),
        };
        println!(
            "  {label:<38} | med={med:7.4}s [{min:.4}..{max:.4}s] | {med_ms_tx:7.3} ms/tx | {med_tx_s:8.1} tx/s | {rpc_str}"
        );
    };
    print_w1("Local POSIX (sync_data)", &w1_posix_fsync, None);
    print_w1("Local POSIX (no fsync)", &w1_posix_nofsync, None);
    print_w1(
        "SharedVolume (Exclusive + dir-lease)",
        &w1_sv_excl,
        Some(&w1_sv_excl_rpcs),
    );
    print_w1(
        "SharedVolume (SharedWrite / unbatched)",
        &w1_sv_sw,
        Some(&w1_sv_sw_rpcs),
    );
    if nfs_dir.is_some() {
        print_w1("NFS (RVISOR_NFS_BENCH_DIR)", &w1_nfs, None);
    } else {
        println!(
            "  {:<38} | skipped (RVISOR_NFS_BENCH_DIR unset)",
            "NFS (RVISOR_NFS_BENCH_DIR)"
        );
    }

    println!(
        "\n--- Workload 2: Small-File Tree Unpack ({unpack_total_files} x {unpack_file_size} B files across {unpack_dirs} dirs) ---"
    );
    let print_w2 = |label: &str, secs: &[f64], rpcs: Option<&[usize]>| {
        let (med, min, max) = median_min_max(secs);
        let med_files_s = unpack_total_files as f64 / med;
        let med_us_file = (med * 1_000_000.0) / unpack_total_files as f64;
        let rpc_str = match rpcs {
            Some(r) => format!(
                "rpcs={:5} ({:.2}/file)",
                r[0],
                r[0] as f64 / unpack_total_files as f64
            ),
            None => "rpcs=    -".to_string(),
        };
        println!(
            "  {label:<38} | med={med:7.4}s [{min:.4}..{max:.4}s] | {med_us_file:7.1} us/file | {med_files_s:8.1} files/s | {rpc_str}"
        );
    };
    print_w2("Local POSIX (sync_data)", &w2_posix_fsync, None);
    print_w2("Local POSIX (no fsync)", &w2_posix_nofsync, None);
    print_w2(
        "SharedVolume (Exclusive + dir-lease)",
        &w2_sv_batched,
        Some(&w2_sv_batched_rpcs),
    );
    print_w2(
        "SharedVolume (SharedWrite / unbatched)",
        &w2_sv_unbatched,
        Some(&w2_sv_unbatched_rpcs),
    );
    if nfs_dir.is_some() {
        print_w2("NFS (RVISOR_NFS_BENCH_DIR)", &w2_nfs, None);
    } else {
        println!(
            "  {:<38} | skipped (RVISOR_NFS_BENCH_DIR unset)",
            "NFS (RVISOR_NFS_BENCH_DIR)"
        );
    }

    println!(
        "\n--- Workload 3: Close-to-Open Cross-Client Handoff Latency ({handoff_rounds} rounds x 4 KiB) ---"
    );
    let print_w3 = |label: &str, stats: &[LatencyStats]| {
        let p50s: Vec<f64> = stats.iter().map(|s| s.p50_us).collect();
        let p95s: Vec<f64> = stats.iter().map(|s| s.p95_us).collect();
        let maxs: Vec<f64> = stats.iter().map(|s| s.max_us).collect();
        let means: Vec<f64> = stats.iter().map(|s| s.mean_us).collect();
        let (p50_med, p50_min, p50_max) = median_min_max(&p50s);
        let (p95_med, _, _) = median_min_max(&p95s);
        let (max_med, _, _) = median_min_max(&maxs);
        let (mean_med, _, _) = median_min_max(&means);
        let rpcs = stats[0].rpcs;
        let rpc_str = if rpcs > 0 {
            format!(
                "rpcs={rpcs:4} ({:.1}/round)",
                rpcs as f64 / handoff_rounds as f64
            )
        } else {
            "rpcs=   -".to_string()
        };
        println!(
            "  {label:<38} | p50={p50_med:7.1} us [{p50_min:.1}..{p50_max:.1}] | p95={p95_med:7.1} us | max={max_med:7.1} us | mean={mean_med:7.1} us | {rpc_str}"
        );
    };
    print_w3("Local POSIX (sync_data)", &w3_posix_fsync);
    print_w3("Local POSIX (no fsync)", &w3_posix_nofsync);
    print_w3("SharedVolume (Exclusive c2o)", &w3_sv_c2o);
    print_w3("SharedVolume (Active recall+flush)", &w3_sv_recall);
    if nfs_dir.is_some() {
        print_w3("NFS (RVISOR_NFS_BENCH_DIR)", &w3_nfs);
    } else {
        println!(
            "  {:<38} | skipped (RVISOR_NFS_BENCH_DIR unset)",
            "NFS (RVISOR_NFS_BENCH_DIR)"
        );
    }
}

fn main() {
    bench_shared_volume_vs_local_posix();
}
