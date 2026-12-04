use rvisor_infra_log::raft::{NodeId, RaftEffect, RaftError, RaftRpc};

use crate::harness::{Scenario, Simulator, others, quiet_scenario, settle};

/// Issue #2392: hold one term-1 AppendEntries request across its sender's re-election in a
/// higher term, then release it to a follower that already learned the higher term. The
/// resulting stale-term rejection (stamped with the leader's current term) must neither
/// confirm a pending ReadIndex round nor refresh check-quorum contact to keep an isolated
/// leader in its role.
#[test]
fn dst_held_append_across_reelection_does_not_confirm_read_round_or_extend_quorum() {
    let mut sim = Simulator::new(
        302_392,
        Scenario {
            max_net_delay_ms: 1,
            max_wal_delay_ms: 0,
            ..quiet_scenario()
        },
    );
    let leader = sim.run_until_leader();
    let term1 = sim.core(leader).current_term();
    settle(&mut sim, leader);
    let followers = others(leader);
    let (held_peer, other) = (followers[0], followers[1]);

    // Trigger a ReadIndex heartbeat in term 1 and capture the AppendEntries sent to `held_peer`.
    let _ = sim.issue_read_index_on_leader(leader);
    let held_pos = sim
        .net
        .iter()
        .position(|m| {
            m.from == leader
                && m.to == held_peer
                && matches!(m.rpc, RaftRpc::AppendEntries { term, .. } if term == term1)
        })
        .expect("expected term-1 AppendEntries to held_peer");
    let held_msg = sim.net.remove(held_pos);

    // Isolate all three nodes while `leader` steps down on check-quorum so neither follower
    // can form a quorum yet and `held_peer` never sees `held_msg`.
    sim.block_both(leader, held_peer);
    sim.block_both(leader, other);
    sim.block_both(other, held_peer);
    for _ in 0..500 {
        sim.step_ms(1);
        if !sim.core(leader).is_leader() {
            break;
        }
    }
    assert!(
        !sim.core(leader).is_leader(),
        "isolated leader must step down on check-quorum"
    );

    // Unblock `leader <-> other` so they form a quorum. If `other` wins first, transfer
    // leadership back to `leader` so `leader` is deterministically re-elected in a higher term.
    sim.blocked.remove(&(leader, other));
    sim.blocked.remove(&(other, leader));
    let mut transfer_requested = false;
    let mut reelected = false;
    for _ in 0..2_000 {
        sim.step_ms(1);
        if sim.core(leader).is_leader() && sim.core(leader).current_term() > term1 {
            reelected = true;
            break;
        }
        if !transfer_requested && sim.core(other).is_leader() {
            let now = sim.local_ms(other);
            let mut eff = Vec::new();
            let _ = sim
                .nodes
                .get_mut(&other)
                .unwrap()
                .core
                .as_mut()
                .unwrap()
                .start_transfer_leadership(Some(leader), now, &mut eff);
            sim.process_effects(other, eff);
            transfer_requested = true;
        }
    }
    assert!(
        reelected,
        "leader {leader} was not re-elected in a higher term"
    );
    let term2 = sim.core(leader).current_term();
    // Unblock `other <-> held_peer` (keeping `leader <-> held_peer` blocked) so `held_peer`
    // learns `term2` from `other` via a denied pre-vote/vote.
    sim.blocked.remove(&(other, held_peer));
    sim.blocked.remove(&(held_peer, other));
    for _ in 0..1_000 {
        sim.step_ms(1);
        if sim.core(held_peer).current_term() >= term2 {
            break;
        }
    }
    assert_eq!(
        sim.core(held_peer).current_term(),
        term2,
        "held_peer should learn term2 from other"
    );
    // Keep `leader` strictly re-elected at `term2`.
    assert!(sim.core(leader).is_leader() && sim.core(leader).current_term() == term2);

    // Now isolate `leader` from `other` too and start a ReadIndex round in `term2`.
    sim.block_both(leader, other);
    let read_req_id = sim.issue_read_index_on_leader(leader);
    assert!(sim.pending_read_min_index.contains_key(&read_req_id));
    // Clear any in-flight term-2 RPCs from `leader` so ONLY the stale rejection can reach it.
    sim.net.retain(|m| m.from != leader && m.to != leader);

    // Deliver the held term-1 AppendEntries to `held_peer` (now at term2) -> produces a
    // stale-term rejection stamped `term2`. Unblock `held_peer -> leader` only for that reply.
    let mut effects = Vec::new();
    let held_now = sim.local_ms(held_peer);
    sim.nodes
        .get_mut(&held_peer)
        .unwrap()
        .core
        .as_mut()
        .unwrap()
        .handle_rpc(held_msg.rpc, held_now, &mut effects);
    let rejection = effects
        .into_iter()
        .find_map(|e| match e {
            RaftEffect::SendRpc { to, rpc } if to == leader => Some(rpc),
            _ => None,
        })
        .expect("held_peer must emit a stale-term rejection");
    assert!(matches!(
        rejection,
        RaftRpc::AppendEntriesResp {
            term,
            success: false,
            read_ctx: 0,
            ..
        } if term == term2
    ));

    // Deliver the stale rejection repeatedly across a check-quorum window and assert:
    // 1. The pending ReadIndex stays pending (never confirmed).
    // 2. The isolated leader still steps down within one check-quorum period.
    let timeout = sim.nodes[&leader].core_cfg.check_quorum_timeout_ms;
    let mut stepped_down_at = None;
    for elapsed in 1..=(timeout + 50) {
        if elapsed == 60 || elapsed == 120 || elapsed == 180 {
            let mut l_eff = Vec::new();
            let l_now = sim.local_ms(leader);
            sim.nodes
                .get_mut(&leader)
                .unwrap()
                .core
                .as_mut()
                .unwrap()
                .handle_rpc(rejection.clone(), l_now, &mut l_eff);
            sim.process_effects(leader, l_eff);
            assert!(
                sim.pending_read_min_index.contains_key(&read_req_id),
                "stale-term rejection must not confirm pending ReadIndex round"
            );
        }
        sim.step_ms(1);
        if !sim.core(leader).is_leader() {
            stepped_down_at = Some(elapsed);
            break;
        }
    }
    assert!(
        stepped_down_at.is_some_and(|e| e <= timeout + 20),
        "stale-term rejections extended isolated leader past check_quorum_timeout_ms ({timeout} ms): stepped_down_at={stepped_down_at:?}"
    );
}

/// Raft §3.10 leadership transfer (issue #426):
/// - Revokes the old leader's lease immediately BEFORE `TimeoutNow` leaves the node so
///   Lease Safety holds even with `lease_reads = true` and ±10% clock skew.
/// - Rejects new proposals while transferring; resumes them if aborted after timeout.
/// - Catches up a lagging target before sending `TimeoutNow`, and completes well below an
///   election timeout even while voters hold an active leader lease.
#[test]
fn dst_leadership_transfer_catches_up_preserves_lease_safety_and_aborts_cleanly() {
    for seed in 0u64..40 {
        let mut sim = Simulator::new(50_000 + seed, quiet_scenario());
        for id in 1..=3 {
            let node = sim.nodes.get_mut(&id).unwrap();
            node.core_cfg.pre_vote = true;
            node.core_cfg.check_quorum = true;
            node.core_cfg.lease_reads = true;
            node.core_cfg.election_timeout_min_ms = 400;
            node.core_cfg.election_timeout_max_ms = 600;
            node.core_cfg.heartbeat_interval_ms = 20;
            node.core_cfg.lease_margin_ms = 50;
            sim.crash_node(id);
            sim.restart_node(id);
        }
        let leader = sim.run_until_leader();
        let followers: Vec<NodeId> = [1, 2, 3].into_iter().filter(|&id| id != leader).collect();
        let (target, other) = (followers[0], followers[1]);
        if seed % 2 == 1 {
            sim.set_clock_rate(leader, 900);
            sim.set_clock_rate(target, 1100);
        }

        // Settle leader lease on the initial leader.
        let settle_idx = sim.propose_on(leader, b"settle");
        for _ in 0..400 {
            sim.step_ms(1);
            if sim.core(leader).applied_index() >= settle_idx && sim.holds_lease(leader) {
                break;
            }
        }
        assert!(
            sim.holds_lease(leader),
            "seed {seed}: leader should hold lease"
        );

        // Partition target briefly and propose so target lags behind the leader's log.
        sim.block_both(leader, target);
        let lag_idx = sim.propose_on(leader, b"catchup-me");
        for _ in 0..100 {
            sim.step_ms(1);
            if sim.core(leader).commit_index() >= lag_idx {
                break;
            }
        }
        assert!(sim.core(target).last_log_index() < lag_idx);

        // Unblock target and start transfer while voters still have a fresh leader lease.
        sim.blocked.remove(&(leader, target));
        sim.blocked.remove(&(target, leader));
        let start_now = sim.now_ms;
        let old_term = sim.core(leader).current_term();
        let mut effects = Vec::new();
        let local_now = sim.local_ms(leader);
        let chosen = sim
            .nodes
            .get_mut(&leader)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .start_transfer_leadership(Some(target), local_now, &mut effects)
            .expect("start transfer");
        assert_eq!(chosen, target);
        // Lease MUST end immediately, before TimeoutNow or AppendEntries are even sent.
        assert!(
            !sim.holds_lease(leader),
            "seed {seed}: old leader must drop its lease immediately on transfer start"
        );
        // Proposals MUST be refused while transferring.
        let mut dummy = Vec::new();
        let paused = sim
            .nodes
            .get_mut(&leader)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .propose_batch(vec![b"blocked".to_vec()], None, local_now, &mut dummy);
        assert!(matches!(paused, Err(RaftError::NotLeader { .. })));

        sim.process_effects(leader, effects);

        // Target must catch up and become leader well below the 400 ms election timeout.
        let mut elected = false;
        for _ in 0..200 {
            sim.step_ms(1);
            // Lease safety: old leader never holds a lease once transfer starts.
            assert!(!sim.holds_lease(leader));
            if sim.core(target).is_leader() && sim.core(target).current_term() > old_term {
                elected = true;
                break;
            }
        }
        assert!(
            elected,
            "seed {seed}: target {target} did not take over within 200 ms (elapsed {} ms)",
            sim.now_ms - start_now
        );

        // New leader commits cleanly, then test timeout + abort against a partitioned node.
        let post_idx = sim.propose_on(target, b"after-transfer");
        for _ in 0..200 {
            sim.step_ms(1);
            if sim.core(target).commit_index() >= post_idx {
                break;
            }
        }
        assert!(sim.core(target).commit_index() >= post_idx);

        sim.block_both(target, other);
        let mut eff2 = Vec::new();
        let t_now = sim.local_ms(target);
        sim.nodes
            .get_mut(&target)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .start_transfer_leadership(Some(other), t_now, &mut eff2)
            .expect("start partitioned transfer");
        sim.process_effects(target, eff2);
        for _ in 0..50 {
            sim.step_ms(1);
        }
        // Abort transfer -> target resumes accepting proposals.
        sim.nodes
            .get_mut(&target)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .abort_transfer_leadership();
        let resumed_idx = sim.propose_on(target, b"after-abort");
        for _ in 0..200 {
            sim.step_ms(1);
            if sim.core(target).commit_index() >= resumed_idx {
                break;
            }
        }
        assert!(sim.core(target).commit_index() >= resumed_idx);
    }
}

/// Regression test for Lease Safety across an aborted leadership transfer when a previously
/// emitted `TimeoutNow` is delayed in the network and delivered after `abort_transfer_leadership()`.
#[test]
fn dst_delayed_timeout_now_after_abort_preserves_lease_safety() {
    let mut sim = Simulator::new(50_999, quiet_scenario());
    for id in 1..=3 {
        let node = sim.nodes.get_mut(&id).unwrap();
        node.core_cfg.pre_vote = true;
        node.core_cfg.check_quorum = true;
        node.core_cfg.lease_reads = true;
        node.core_cfg.election_timeout_min_ms = 400;
        node.core_cfg.election_timeout_max_ms = 600;
        node.core_cfg.heartbeat_interval_ms = 20;
        node.core_cfg.lease_margin_ms = 50;
        sim.crash_node(id);
        sim.restart_node(id);
    }
    let leader = sim.run_until_leader();
    let followers: Vec<NodeId> = [1, 2, 3].into_iter().filter(|&id| id != leader).collect();
    let target = followers[0];

    // Establish leader lease and ensure target is caught up.
    let settle_idx = sim.propose_on(leader, b"settle");
    for _ in 0..400 {
        sim.step_ms(1);
        if sim.core(leader).applied_index() >= settle_idx
            && sim.core(target).last_log_index() >= settle_idx
            && sim.holds_lease(leader)
        {
            break;
        }
    }
    assert!(sim.holds_lease(leader), "leader should hold initial lease");

    // Start transfer so leader emits TimeoutNow, but intercept and hold the TimeoutNow RPC
    // to simulate an arbitrary network delay until AFTER abort_transfer_leadership().
    let old_term = sim.core(leader).current_term();
    let mut effects = Vec::new();
    let local_now = sim.local_ms(leader);
    sim.nodes
        .get_mut(&leader)
        .and_then(|n| n.core.as_mut())
        .unwrap()
        .start_transfer_leadership(Some(target), local_now, &mut effects)
        .expect("start transfer");

    let mut held_timeout_now = None;
    let mut rest = Vec::new();
    for eff in effects {
        match eff {
            RaftEffect::SendRpc {
                to,
                rpc: rpc @ RaftRpc::TimeoutNow { .. },
            } if to == target => {
                held_timeout_now = Some(rpc);
            }
            other => rest.push(other),
        }
    }
    let delayed_rpc = held_timeout_now.expect("caught-up target should receive TimeoutNow");
    sim.process_effects(leader, rest);

    // Abort transfer before the delayed TimeoutNow arrives, then let heartbeats flow so the
    // leader would otherwise re-establish a term-T lease.
    sim.nodes
        .get_mut(&leader)
        .and_then(|n| n.core.as_mut())
        .unwrap()
        .abort_transfer_leadership();
    for _ in 0..80 {
        sim.step_ms(1);
        assert!(
            !sim.holds_lease(leader),
            "leader must not regain a term-T lease after TimeoutNow was emitted"
        );
    }

    // Leader can still accept proposals and serve ReadIndex after abort.
    let post_abort = sim.propose_on(leader, b"still-writable");
    for _ in 0..100 {
        sim.step_ms(1);
        assert!(!sim.holds_lease(leader));
        if sim.core(leader).commit_index() >= post_abort {
            break;
        }
    }
    assert!(sim.core(leader).commit_index() >= post_abort);

    // Now deliver the delayed TimeoutNow to `target` while blocking leader <-> target so
    // `target` can win term T+1 via the third node before the old leader hears about term T+1.
    sim.block_both(leader, target);
    let mut target_effects = Vec::new();
    let target_now = sim.local_ms(target);
    sim.nodes
        .get_mut(&target)
        .and_then(|n| n.core.as_mut())
        .unwrap()
        .handle_rpc(delayed_rpc, target_now, &mut target_effects);
    sim.process_effects(target, target_effects);

    let mut target_elected = false;
    for _ in 0..200 {
        sim.step_ms(1);
        if sim.core(target).is_leader() && sim.core(target).current_term() > old_term {
            // Lease Safety invariant: at the moment target leads term T+1, the old leader
            // (still in term T, partitioned from target) MUST NOT hold a lease.
            assert!(
                !sim.holds_lease(leader),
                "Lease Safety violated: old leader held term-T lease while target led term T+1"
            );
            target_elected = true;
            break;
        }
    }
    assert!(
        target_elected,
        "delayed TimeoutNow should still allow target to elect in term T+1"
    );
}
