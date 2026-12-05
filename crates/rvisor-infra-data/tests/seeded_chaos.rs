#![forbid(unsafe_code)]

//! Multi-seed deterministic chaos integration suite for `rvisor-infra-data`.
//!
//! Exercises real 3-node mTLS + Raft clusters through `ChaosNetworkProxy`,
//! `FaultInjectingDataLog`, and `SkewedClock`, asserting:
//! 1. Zero double-debit in `DictDebit` across leader kills, partitions, and disk fsync errors.
//! 2. Zero lost committed writes (`DictPut` and `CounterAdd`).
//! 3. Zero cross-tenant visibility across signed `DataGrant` scopes and `rvisor.control`.
//!
//! Set `RVISOR_CHAOS_SEED=<u64>` to drive a single specific seed (also used by
//! `cargo xtask chaos --seed <N>`).

use rvisor_infra_data::chaos::{ChaosRunConfig, ChaosRunReport, run_seeded_chaos};

fn assert_chaos_report_healthy(report: &ChaosRunReport) {
    assert!(
        report.committed_writes >= 1,
        "seed {}: expected committed writes >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.total_debits_applied >= 1,
        "seed {}: expected total_debits_applied >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.leader_kills >= 1,
        "seed {}: expected leader_kills >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.asymmetric_partitions >= 1,
        "seed {}: expected asymmetric_partitions >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.packets_dropped >= 1,
        "seed {}: expected packets_dropped >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.clock_skews_applied >= 1,
        "seed {}: expected clock_skews_applied >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.disk_enospc_injected >= 1,
        "seed {}: expected disk_enospc_injected >= 1, got {report:?}",
        report.seed
    );
    assert!(
        report.disk_fsync_errors_injected >= 1,
        "seed {}: expected disk_fsync_errors_injected >= 1, got {report:?}",
        report.seed
    );
    assert_eq!(report.tenants_verified, 3);
}

#[test]
fn seeded_chaos_multi_seed_invariants() {
    let seeds: Vec<u64> = match std::env::var("RVISOR_CHAOS_SEED") {
        Ok(raw) => vec![
            raw.trim()
                .parse::<u64>()
                .expect("RVISOR_CHAOS_SEED must be a valid u64"),
        ],
        Err(_) => vec![1, 42, 1337],
    };

    for seed in seeds {
        let report = run_seeded_chaos(ChaosRunConfig::for_seed(seed))
            .unwrap_or_else(|err| panic!("seeded chaos failed for seed {seed}: {err}"));
        assert_eq!(report.seed, seed);
        assert_chaos_report_healthy(&report);
    }
}
