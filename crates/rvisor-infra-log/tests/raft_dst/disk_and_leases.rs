use rvisor_infra_log::raft::{EntryKind, NodeId, Role};

use crate::harness::{Scenario, Simulator, others, quiet_scenario, settle};

// --- Issue 301: outcome-unknown proposals, replies off the sync path ---

/// Why a proposal that was appended before its leader was deposed cannot be answered with a
/// clean rejection: the entry reached one follower, the leader lost leadership without ever
/// seeing an acknowledgement, and the entry then committed under the next leader.
#[test]
fn dst_entry_of_deposed_leader_commits_under_next_leader() {
    let mut sim = Simulator::new(301_001, quiet_scenario());
    let leader = sim.run_until_leader();
    let term = sim.core(leader).current_term();
    let others: Vec<NodeId> = (1..=3).filter(|&id| id != leader).collect();
    let (reached, cut_off) = (others[0], others[1]);

    sim.block_both(leader, cut_off);
    sim.blocked.insert((reached, leader), true);
    let payload = b"in-doubt".to_vec();
    let idx = sim.propose_on(leader, &payload);

    for _ in 0..200 {
        sim.step();
        if sim.committed_truth.contains_key(&idx) {
            break;
        }
    }
    assert!(
        sim.leadership_lost.contains(&leader),
        "the leader must report LeadershipLost for its pending proposal"
    );
    assert_ne!(sim.core(leader).role(), Role::Leader);
    assert!(sim.core(leader).commit_index() < idx);
    assert_eq!(
        sim.committed_truth.get(&idx),
        Some(&(term, EntryKind::Normal, payload)),
        "the deposed leader's entry committed under the next leader"
    );
}

/// A follower whose disk stalls for five check-quorum windows still answers heartbeats at
/// once, so neither one stalled follower nor a stalled majority deposes a healthy leader;
/// with a majority stalled nothing commits until a follower's sync lands.
#[test]
fn dst_stalled_follower_disks_do_not_depose_leader() {
    let mut sim = Simulator::new(301_002, quiet_scenario());
    let leader = sim.run_until_leader();
    let term = sim.core(leader).current_term();
    let followers = others(leader);
    let stall_ms = 1_000;

    sim.stall_disk(followers[0], stall_ms);
    let before = sim.core(leader).commit_index();
    for _ in 0..stall_ms / 20 {
        sim.propose_on(leader, b"one-stalled");
        sim.step();
    }
    assert_eq!(sim.current_leaders(), vec![leader]);
    assert_eq!(sim.core(leader).current_term(), term);
    assert!(sim.core(leader).commit_index() > before);
    settle(&mut sim, leader);

    let frozen = sim.core(leader).commit_index();
    sim.stall_disk(followers[0], stall_ms);
    sim.stall_disk(followers[1], stall_ms);
    let mut last = 0;
    for _ in 0..stall_ms / 20 - 1 {
        last = sim.propose_on(leader, b"majority-stalled");
        sim.step();
        assert_eq!(
            sim.core(leader).commit_index(),
            frozen,
            "committed an entry no follower has synced"
        );
    }
    assert_eq!(sim.current_leaders(), vec![leader]);
    assert_eq!(sim.core(leader).current_term(), term);
    assert!(sim.leadership_lost.is_empty());

    settle(&mut sim, leader);
    assert!(sim.core(leader).commit_index() >= last);
    assert_eq!(sim.core(leader).current_term(), term);
}

/// Every node crashes while both followers' disks are stalled and heartbeats are being
/// answered: no entry the leader committed before the crash is lost after restart.
#[test]
fn dst_crash_with_stalled_follower_disks_loses_no_committed_entry() {
    let mut sim = Simulator::new(301_003, quiet_scenario());
    let leader = sim.run_until_leader();
    let followers = others(leader);
    for _ in 0..5 {
        sim.propose_on(leader, b"durable");
        sim.step();
    }
    settle(&mut sim, leader);
    let committed = sim.committed_truth.clone();
    let commit_before = sim.core(leader).commit_index();
    assert!(committed.len() as u64 >= commit_before);

    sim.stall_disk(followers[0], 10_000);
    sim.stall_disk(followers[1], 10_000);
    for _ in 0..20 {
        sim.propose_on(leader, b"in-doubt");
        sim.step();
    }
    assert_eq!(sim.current_leaders(), vec![leader]);
    assert_eq!(sim.core(leader).commit_index(), commit_before);

    for id in 1..=3 {
        sim.crash_node(id);
    }
    sim.disk_stall_until.clear();
    for id in 1..=3 {
        sim.restart_node(id);
    }
    let new_leader = sim.run_until_leader();
    assert!(sim.core(new_leader).commit_index() >= commit_before);
    for (&idx, (term, kind, payload)) in &committed {
        let e = sim
            .core(new_leader)
            .entry_at(idx)
            .expect("committed entry kept");
        assert_eq!((&e.term, &e.kind, &e.payload), (term, kind, payload));
    }
}

/// Random disk stalls on top of crashes, partitions, snapshots and reads, with the Durable
/// Commit invariant checked on every step.
#[test]
fn dst_disk_stalls_with_crashes_1000_seeds() {
    for seed in 20_000..21_000 {
        let mut sim = Simulator::new(
            seed,
            Scenario {
                node_count: if seed % 2 == 0 { 3 } else { 5 },
                pre_vote: true,
                check_quorum: true,
                drop_pct: 5,
                dup_pct: 5,
                max_net_delay_ms: 20,
                max_wal_delay_ms: 20,
                enable_partitions: seed % 2 == 0,
                enable_crashes: true,
                enable_snapshots: seed % 3 == 0,
                enable_reconfig: false,
                enable_read_index: true,
                chaos_steps: 80,
            },
        );
        sim.disk_stall_pct = 10;
        sim.run();
    }
}

/// Issue 301, leader lease: a leader cut off from both followers stops claiming its lease
/// while it still believes it leads, and before the other two can elect a leader and commit.
#[test]
fn dst_partitioned_leader_lease_ends_before_a_new_leader_commits() {
    let mut sim = Simulator::new(301_004, quiet_scenario());
    let old = sim.run_until_leader();
    let term = sim.core(old).current_term();
    sim.propose_on(old, b"before");
    settle(&mut sim, old);
    assert!(sim.holds_lease(old), "a settled leader holds its lease");

    for f in others(old) {
        sim.block_both(old, f);
    }
    let mut lease_end = None;
    let mut proposed = false;
    for _ in 0..2_000 {
        sim.step_ms(1);
        if lease_end.is_none() && !sim.holds_lease(old) {
            assert_eq!(
                sim.core(old).role(),
                Role::Leader,
                "lease ends before step-down"
            );
            lease_end = Some(sim.now_ms);
        }
        if let Some(&new) = sim
            .current_leaders()
            .iter()
            .find(|&&id| sim.core(id).current_term() > term)
        {
            if !proposed {
                sim.propose_on(new, b"after");
                proposed = true;
            }
            if sim
                .committed_truth
                .values()
                .any(|(_, _, p)| p.as_slice() == b"after")
            {
                let lease_end = lease_end.expect("lease ended");
                assert!(lease_end < sim.now_ms);
                return;
            }
        }
    }
    panic!("no new leader committed a write");
}

/// A follower that answered the lease heartbeat and restarts at once must not hand its vote
/// to another candidate inside the lease: it refuses votes for one election timeout.
#[test]
fn dst_restarted_follower_does_not_break_the_lease() {
    for seed in 0..300 {
        let mut sim = Simulator::new(301_100 + seed, quiet_scenario());
        let leader = sim.run_until_leader();
        let term = sim.core(leader).current_term();
        settle(&mut sim, leader);
        let followers = others(leader);
        let (anchor, other) = (followers[0], followers[1]);

        sim.block_both(leader, other);
        for _ in 0..8 + seed % 8 {
            sim.step();
        }
        assert!(sim.holds_lease(leader), "lease held through the anchor");

        sim.crash_node(anchor);
        sim.restart_node(anchor);
        sim.block_both(leader, anchor);
        let elected = (0..2_000).any(|_| {
            sim.step_ms(1);
            sim.current_leaders()
                .iter()
                .any(|&id| sim.core(id).current_term() > term)
        });
        assert!(elected, "seed {seed}: no new leader was elected");
    }
}

/// Lease Safety over the partition and crash seed mix, with ReadIndex, disk stalls and
/// clocks within ±10% of real time (the 30 ms margin of 80 ms covers that).
#[test]
fn dst_lease_safety_partitions_and_crashes_1000_seeds() {
    for seed in 21_000..22_000 {
        let mut sim = Simulator::new(
            seed,
            Scenario {
                node_count: if seed % 2 == 0 { 3 } else { 5 },
                pre_vote: seed % 3 != 0,
                check_quorum: true,
                drop_pct: 8,
                dup_pct: 5,
                max_net_delay_ms: 30,
                max_wal_delay_ms: 20,
                enable_partitions: true,
                enable_crashes: seed % 2 == 1,
                enable_snapshots: seed % 4 == 0,
                enable_reconfig: seed % 5 == 0,
                enable_read_index: true,
                chaos_steps: 80,
            },
        );
        sim.disk_stall_pct = 5;
        sim.skew_clocks(100);
        sim.run();
    }
}

/// The lease is not dated from the arrival of any reply: an acknowledgement held back by a
/// slow disk (echoing a context the leader already had) arrives after the follower's
/// vote-refusal window has run out. A held reply with a new context is in
/// `dst_lease_ends_before_the_earliest_possible_election`.
#[test]
fn dst_lease_is_dated_from_the_send_not_the_reply() {
    for seed in 0..300 {
        let mut sim = Simulator::new(301_400 + seed, quiet_scenario());
        let leader = sim.run_until_leader();
        let term = sim.core(leader).current_term();
        settle(&mut sim, leader);
        let followers = others(leader);
        let (anchor, other) = (followers[0], followers[1]);

        sim.block_both(leader, other);
        for _ in 0..seed % 8 {
            sim.step();
        }
        sim.stall_disk(anchor, 150);
        sim.propose_on(leader, b"held-back");
        for _ in 0..5 {
            sim.step_ms(1);
        }
        sim.blocked.insert((leader, anchor), true);
        let elected = (0..2_000).any(|_| {
            sim.step_ms(1);
            sim.current_leaders()
                .iter()
                .any(|&id| sim.core(id).current_term() > term)
        });
        assert!(elected, "seed {seed}: no new leader was elected");
    }
}

/// The adversary for the lease: 1 ms network and steps, synchronous disks, clocks within
/// ±10% of real time, and a candidate that retries every few ms. The old leader is cut off
/// from the anchor follower right after the anchor's last acknowledgement, which in odd seeds
/// is held in the network for longer than the margin. Half the seeds put the leader's clock
/// at -10% and the anchor's at +10%. A new leader is then elected as soon as the anchor's
/// refusal window allows. The 14 ms margin is about the least ±10% needs over 80 ms, so the
/// closest seed has a few ms of slack: a lease 5 ms longer, or one dated from when a reply
/// arrived, fails here.
#[test]
fn dst_lease_ends_before_the_earliest_possible_election() {
    const LEASE_MARGIN_MS: u64 = 14;
    let mut min_slack = i64::MAX;
    for seed in 0..400u64 {
        let mut sim = Simulator::new(
            301_800 + seed,
            Scenario {
                max_net_delay_ms: 1,
                max_wal_delay_ms: 0,
                ..quiet_scenario()
            },
        );
        sim.skew_clocks(100);
        for id in 1..=3 {
            sim.nodes.get_mut(&id).unwrap().core_cfg.lease_margin_ms = LEASE_MARGIN_MS;
            sim.crash_node(id);
            sim.restart_node(id);
        }
        let leader = sim.run_until_leader();
        let term = sim.core(leader).current_term();
        settle(&mut sim, leader);
        let followers = others(leader);
        let (anchor, eager) = (followers[0], followers[1]);
        if seed % 4 < 2 {
            sim.set_clock_rate(leader, 900);
            sim.set_clock_rate(anchor, 1100);
        }

        sim.block_both(leader, eager);
        let node = sim.nodes.get_mut(&eager).unwrap();
        node.core_cfg.election_timeout_min_ms = 2;
        node.core_cfg.election_timeout_max_ms = 4;
        sim.crash_node(eager);
        sim.restart_node(eager);
        for _ in 0..seed % 40 {
            sim.step_ms(1);
        }

        sim.hold_reply = Some((anchor, leader, if seed % 2 == 1 { 60 } else { 0 }));
        while sim.held_replies == 0 {
            sim.step_ms(1);
        }
        sim.blocked.insert((leader, anchor), true);

        let mut lease_end = None;
        let elected_at = (0..3_000).find_map(|_| {
            sim.step_ms(1);
            if lease_end.is_none() && !sim.holds_lease(leader) {
                lease_end = Some(sim.now_ms);
            }
            sim.current_leaders()
                .iter()
                .any(|&id| sim.core(id).current_term() > term)
                .then_some(sim.now_ms)
        });
        let elected_at = elected_at.unwrap_or_else(|| panic!("seed {seed}: no new leader"));
        let lease_end = lease_end.unwrap_or_else(|| panic!("seed {seed}: lease never ended"));
        let slack = elected_at as i64 - lease_end as i64;
        assert!(
            slack >= 0,
            "seed {seed}: lease outlived the election by {}",
            -slack
        );
        min_slack = min_slack.min(slack);
    }
    eprintln!("minimum slack between lease end and the next leader: {min_slack} ms");
    assert!(
        min_slack <= 5,
        "the adversary no longer elects close to the lease end"
    );
}
