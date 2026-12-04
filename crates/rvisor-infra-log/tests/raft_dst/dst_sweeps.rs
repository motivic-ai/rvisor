use rvisor_infra_log::raft::Role;

use crate::harness::{Scenario, Simulator, run_seed_range};

#[test]
fn dst_basic_elections_and_commits_1000_seeds() {
    run_seed_range(0, 1_000, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 3 != 0,
        check_quorum: true,
        drop_pct: 10,
        dup_pct: 5,
        max_net_delay_ms: 25,
        max_wal_delay_ms: 10,
        enable_partitions: false,
        enable_crashes: false,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 45,
    });
}

#[test]
fn dst_asymmetric_partitions_and_heal_1500_seeds() {
    run_seed_range(1_000, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 2 == 0,
        check_quorum: true,
        drop_pct: 12,
        dup_pct: 8,
        max_net_delay_ms: 30,
        max_wal_delay_ms: 12,
        enable_partitions: true,
        enable_crashes: false,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 55,
    });
}

#[test]
fn dst_crash_restart_and_async_wal_1500_seeds() {
    run_seed_range(2_500, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 3 != 0,
        check_quorum: true,
        drop_pct: 8,
        dup_pct: 5,
        max_net_delay_ms: 20,
        max_wal_delay_ms: 30,
        enable_partitions: seed % 2 == 0,
        enable_crashes: true,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 55,
    });
}

#[test]
fn dst_snapshots_and_install_snapshot_1500_seeds() {
    run_seed_range(4_000, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: true,
        check_quorum: true,
        drop_pct: 10,
        dup_pct: 6,
        max_net_delay_ms: 25,
        max_wal_delay_ms: 15,
        enable_partitions: true,
        enable_crashes: true,
        enable_snapshots: true,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 60,
    });
}

#[test]
fn dst_dynamic_membership_reconfig_1500_seeds() {
    run_seed_range(5_500, 1_500, |seed| Scenario {
        node_count: 3,
        pre_vote: seed % 4 != 0,
        check_quorum: true,
        drop_pct: 8,
        dup_pct: 4,
        max_net_delay_ms: 20,
        max_wal_delay_ms: 12,
        enable_partitions: seed % 2 == 0,
        enable_crashes: true,
        enable_snapshots: seed % 2 == 1,
        enable_reconfig: true,
        enable_read_index: false,
        chaos_steps: 65,
    });
}

#[test]
fn dst_read_index_linearizability_1500_seeds() {
    run_seed_range(7_000, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 2 == 0,
        check_quorum: true,
        drop_pct: 10,
        dup_pct: 6,
        max_net_delay_ms: 25,
        max_wal_delay_ms: 15,
        enable_partitions: true,
        enable_crashes: true,
        enable_snapshots: seed % 3 == 0,
        enable_reconfig: false,
        enable_read_index: true,
        chaos_steps: 55,
    });
}

#[test]
fn dst_prevote_prevents_partitioned_term_inflation() {
    let mut sim = Simulator::new(
        42_4242,
        Scenario {
            node_count: 3,
            pre_vote: true,
            check_quorum: true,
            drop_pct: 0,
            dup_pct: 0,
            max_net_delay_ms: 4,
            max_wal_delay_ms: 2,
            enable_partitions: false,
            enable_crashes: false,
            enable_snapshots: false,
            enable_reconfig: false,
            enable_read_index: false,
            chaos_steps: 0,
        },
    );

    // Elect initial leader cleanly.
    let mut initial_leader = None;
    for _ in 0..40 {
        sim.now_ms += 20;
        sim.deliver_ready_wal();
        sim.deliver_ready_net();
        sim.tick_all();
        sim.assert_invariants();
        if let Some(&lid) = sim.current_leaders().first() {
            initial_leader = Some(lid);
            break;
        }
    }
    let leader_id = initial_leader.expect("initial leader elected");
    let term_before = sim.nodes[&leader_id].core.as_ref().unwrap().current_term();
    let victim = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .unwrap();

    // Partition `victim` for 2,000 ms (many election timeouts).
    for other in [1u64, 2, 3] {
        if other != victim {
            sim.blocked.insert((victim, other), true);
            sim.blocked.insert((other, victim), true);
        }
    }
    for _ in 0..100 {
        sim.now_ms += 20;
        sim.deliver_ready_wal();
        sim.deliver_ready_net();
        sim.tick_all();
        sim.assert_invariants();
    }

    // Victim must NOT have inflated its term while isolated!
    assert_eq!(
        sim.nodes[&victim].core.as_ref().unwrap().current_term(),
        term_before,
        "PreVote must prevent partitioned node from inflating its term"
    );

    // Heal partition and run for another 600 ms: healthy leader must keep leadership at same term!
    sim.blocked.clear();
    for _ in 0..30 {
        sim.now_ms += 20;
        sim.deliver_ready_wal();
        sim.deliver_ready_net();
        sim.tick_all();
        sim.assert_invariants();
    }
    assert_eq!(
        sim.nodes[&leader_id].core.as_ref().unwrap().role(),
        Role::Leader,
        "reconnecting partitioned node must not disrupt healthy leader"
    );
    assert_eq!(
        sim.nodes[&leader_id].core.as_ref().unwrap().current_term(),
        term_before,
        "cluster term must remain unchanged after partitioned node reconnects"
    );
}

#[test]
fn dst_chaos_all_faults_combined_1500_seeds() {
    run_seed_range(8_500, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 2 == 0,
        check_quorum: true,
        drop_pct: 15,
        dup_pct: 10,
        max_net_delay_ms: 35,
        max_wal_delay_ms: 25,
        enable_partitions: true,
        enable_crashes: true,
        enable_snapshots: true,
        enable_reconfig: true,
        enable_read_index: true,
        chaos_steps: 65,
    });
}
