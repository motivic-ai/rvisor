#![forbid(unsafe_code)]

//! Smoke test for Guest-VFS `VolumeFs` vs `ExtentFs` workloads (SQLite rollback-journal
//! transactions and small-file unpack + verify).
//!
//! Full 3-trial release benchmarks live in `benches/vfs_workload_bench.rs`.

#[allow(dead_code)]
#[path = "../benches/vfs_workload_bench/harness.rs"]
mod harness;

use rvisor_warden_volume::VolumeId;

use harness::{BenchColumn, GuestVfsEnv, run_small_file_unpack, run_sqlite_rollback_journal};

// Fast Default Smoke Test (always runs in `cargo test -p rvisor-warden-volume`)
// ---------------------------------------------------------------------------

#[test]
fn vfs_workload_smoke_sqlite_journal_and_unpack() {
    let mut next_vol_id: VolumeId = 5000;
    for col in BenchColumn::ALL {
        let env_sql = GuestVfsEnv::new(col, next_vol_id);
        next_vol_id += 1;
        let sql_res = run_sqlite_rollback_journal(&env_sql, 5);
        if col.is_volume() {
            assert!(sql_res.rpcs > 0, "expected volume RPCs for {}", col.label());
        } else {
            assert_eq!(sql_res.rpcs, 0);
        }
        drop(env_sql);

        let env_unpack = GuestVfsEnv::new(col, next_vol_id);
        next_vol_id += 1;
        let unpack_res = run_small_file_unpack(&env_unpack, 2, 2, 20);
        if col.is_volume() {
            assert!(
                unpack_res.unpack_rpcs > 0,
                "expected volume unpack RPCs for {}",
                col.label()
            );
        } else {
            assert_eq!(unpack_res.unpack_rpcs, 0);
            assert_eq!(unpack_res.verify_rpcs, 0);
        }
    }
}
