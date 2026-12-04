use super::*;
use crate::raft::wire::ConfChange;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

fn dummy_addr(id: NodeId) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10_000 + id as u16)
}

fn test_config(
    id: NodeId,
    heartbeat_ms: u64,
    election_min_ms: u64,
    election_max_ms: u64,
    lease_reads: bool,
) -> RaftCoreConfig {
    let mut cfg = RaftCoreConfig::new(id);
    cfg.heartbeat_interval_ms = heartbeat_ms;
    cfg.election_timeout_min_ms = election_min_ms;
    cfg.election_timeout_max_ms = election_max_ms;
    cfg.check_quorum_timeout_ms = election_max_ms * 2;
    cfg.lease_reads = lease_reads;
    cfg
}

/// Process local persistence and apply effects on a single node, returning outbound RPCs.
fn drain_local_effects(
    node: &mut RaftCore,
    effects: Vec<RaftEffect>,
    now_ms: u64,
) -> Vec<(NodeId, RaftRpc)> {
    let mut out_rpcs = Vec::new();
    let mut queue: VecDeque<RaftEffect> = effects.into();
    while let Some(eff) = queue.pop_front() {
        match eff {
            RaftEffect::SendRpc { to, rpc } => out_rpcs.push((to, rpc)),
            RaftEffect::BroadcastRpc { targets, rpc } => {
                for to in targets {
                    out_rpcs.push((to, rpc.clone()));
                }
            }
            RaftEffect::Persist(req) => {
                let mut more = Vec::new();
                node.on_persisted(
                    PersistAck {
                        persist_id: req.persist_id,
                    },
                    now_ms,
                    &mut more,
                );
                queue.extend(more);
            }
            RaftEffect::ApplyCommitted { up_to_index, .. } => {
                let mut more = Vec::new();
                node.on_applied(up_to_index, &mut more);
                queue.extend(more);
            }
            RaftEffect::InstallLocalSnapshot(snap) => {
                let mut more = Vec::new();
                node.on_snapshot_restored(snap.last_included_index, None, &mut more)
                    .unwrap();
                queue.extend(more);
            }
            RaftEffect::CompleteReadIndex { .. }
            | RaftEffect::ConfigChanged(_)
            | RaftEffect::LeadershipLost { .. } => {}
        }
    }
    out_rpcs
}

/// Deliver a set of RPCs between node 2 (leader) and node 3 (healthy follower),
/// collecting all RPCs addressed to node 1 (the isolated/probe peer) instead of delivering them.
fn pump_leader_and_node3(
    node2: &mut RaftCore,
    node3: &mut RaftCore,
    initial_rpcs: Vec<(NodeId, RaftRpc)>,
    now_ms: u64,
    rpcs_to_node1: &mut Vec<RaftRpc>,
) {
    let mut in_flight: VecDeque<(NodeId, RaftRpc)> = initial_rpcs.into();
    while let Some((to, rpc)) = in_flight.pop_front() {
        match to {
            1 => rpcs_to_node1.push(rpc),
            2 => {
                let mut eff = Vec::new();
                node2.handle_rpc(rpc, now_ms, &mut eff);
                in_flight.extend(drain_local_effects(node2, eff, now_ms));
            }
            3 => {
                let mut eff = Vec::new();
                node3.handle_rpc(rpc, now_ms, &mut eff);
                in_flight.extend(drain_local_effects(node3, eff, now_ms));
            }
            _ => {}
        }
    }
}

#[test]
fn raft_stop_transfer_skips_higher_match() {
    let (_, mut leader, _, now) = elect_node2_with_node1_dropped(25, 100, 200, false);
    let matched = leader.peer_match_index(3).unwrap();
    assert!(matched > leader.peer_match_index(1).unwrap());
    leader.handle_rpc(
        RaftRpc::AppendEntriesResp {
            term: leader.current_term(),
            from: 3,
            success: true,
            match_index: matched,
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
            read_ctx: 0,
            stopped: true,
        },
        now,
        &mut Vec::new(),
    );
    assert_eq!(
        leader.start_transfer_leadership(None, now, &mut Vec::new()),
        Ok(1)
    );
}

#[test]
fn raft_stop_late_healthy_reply() {
    let (_, mut leader, _, now) = elect_node2_with_node1_dropped(25, 100, 200, false);
    let term = leader.current_term();
    let mut effects = Vec::new();
    let (index, _) = leader
        .propose_conf_change(
            ConfChange::AddLearner {
                node_id: 4,
                addr: dummy_addr(4),
            },
            now,
            &mut effects,
        )
        .unwrap();
    drain_local_effects(&mut leader, effects, now);
    let ack = |from, read_ctx, stopped| RaftRpc::AppendEntriesResp {
        term,
        from,
        read_ctx,
        stopped,
        success: true,
        match_index: index,
        conflict_term: LeaderTerm(0),
        conflict_index: 0,
    };
    let mut effects = Vec::new();
    leader.send_heartbeats_or_retries(now, &mut effects);
    let older = leader.read_ctx_seq;
    leader.send_heartbeats_or_retries(now, &mut effects);
    let current = leader.read_ctx_seq;
    assert!(current > older);
    for peer in [3, 4] {
        leader.handle_rpc(ack(peer, older, true), now, &mut effects);
    }
    assert_eq!(leader.commit_index(), index);
    let promote = ConfChange::PromoteLearner { node_id: 4 };
    for ctx in [older, current] {
        for peer in [3, 4] {
            leader.handle_rpc(ack(peer, ctx, false), now, &mut effects);
        }
        assert_eq!(
            leader.start_transfer_leadership(None, now, &mut effects),
            Ok(1),
            "healthy context {ctx}"
        );
        leader.abort_transfer_leadership();
        assert!(
            matches!(leader.propose_conf_change(promote.clone(), now, &mut effects),
            Err(RaftError::InvalidConfig(s)) if s.contains("stopped"))
        );
    }
    leader.send_heartbeats_or_retries(now, &mut effects);
    let fresh = leader.read_ctx_seq;
    assert!(fresh > current);
    for peer in [3, 4] {
        leader.handle_rpc(ack(peer, fresh, false), now, &mut effects);
    }
    assert_eq!(
        leader.start_transfer_leadership(None, now, &mut effects),
        Ok(3)
    );
    leader.abort_transfer_leadership();
    leader
        .propose_conf_change(promote, now, &mut effects)
        .unwrap();
}

/// Elect node 2 as leader in a 3-node cluster with node 3's vote, dropping all RPCs
/// to node 1 so node 1 remains in `probe_mode = true, inflight_rpcs = 1` after the
/// leader's initial `AppendEntries(noop)`.
fn elect_node2_with_node1_dropped(
    heartbeat_ms: u64,
    election_min_ms: u64,
    election_max_ms: u64,
    lease_reads: bool,
) -> (RaftCore, RaftCore, RaftCore, u64) {
    let cluster = ClusterConfig::voters_only(vec![
        (1, dummy_addr(1)),
        (2, dummy_addr(2)),
        (3, dummy_addr(3)),
    ]);
    let node1 = RaftCore::new(
        test_config(
            1,
            heartbeat_ms,
            election_min_ms,
            election_max_ms,
            lease_reads,
        ),
        cluster.clone(),
        RecoveredState::default(),
        0,
    );
    let mut node2 = RaftCore::new(
        test_config(
            2,
            heartbeat_ms,
            election_min_ms,
            election_max_ms,
            lease_reads,
        ),
        cluster.clone(),
        RecoveredState::default(),
        0,
    );
    let mut node3 = RaftCore::new(
        test_config(
            3,
            heartbeat_ms,
            election_min_ms,
            election_max_ms,
            lease_reads,
        ),
        cluster,
        RecoveredState::default(),
        0,
    );

    // Advance past node 2's election deadline and node 3's start-up vote refusal window.
    let elect_ms = node2.next_deadline_ms().max(election_min_ms);
    let mut eff = Vec::new();
    node2.tick(elect_ms, &mut eff);
    let rpcs = drain_local_effects(&mut node2, eff, elect_ms);
    let mut dropped_for_1 = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, elect_ms, &mut dropped_for_1);

    assert_eq!(node2.role(), Role::Leader, "node 2 must be elected leader");
    assert!(
        node2.commit_index() >= node2.leader_noop_index,
        "node 2 must commit its election noop with node 3"
    );
    assert_eq!(
        node2.applied_index(),
        node2.commit_index(),
        "node 2 must apply its election noop"
    );
    let p1 = &node2.peers[&1];
    assert!(p1.probe_mode, "node 1 must still be in probe_mode");
    assert_eq!(
        p1.inflight_rpcs, 1,
        "node 1 must have the dropped initial noop AppendEntries in flight"
    );

    (node1, node2, node3, elect_ms)
}

fn read_heartbeat_to_node1(leader: &mut RaftCore, req_id: u64, now: u64) -> RaftRpc {
    let mut effects = Vec::new();
    leader.read_index(req_id, now, &mut effects);
    effects
        .into_iter()
        .find_map(|effect| match effect {
            RaftEffect::SendRpc { to: 1, rpc } => Some(rpc),
            _ => None,
        })
        .unwrap()
}

fn stale_rejection_and_read_round() -> (RaftCore, RaftCore, RaftRpc, RaftRpc, u64) {
    let (mut follower, mut leader, mut other, start) =
        elect_node2_with_node1_dropped(50, 200, 400, true);
    let old_heartbeat = read_heartbeat_to_node1(&mut leader, 1, start);

    let mut effects = Vec::new();
    let timeout = start + leader.cfg.check_quorum_timeout_ms + 1;
    leader.tick(timeout, &mut effects);
    assert_eq!(leader.role(), Role::Follower);
    effects.clear();
    let election = leader.next_deadline_ms();
    leader.tick(election, &mut effects);
    let rpcs = drain_local_effects(&mut leader, effects, election);
    pump_leader_and_node3(&mut leader, &mut other, rpcs, election, &mut Vec::new());
    assert!(leader.is_leader());
    assert_eq!(leader.current_term(), LeaderTerm(2));

    // Node 1 learns term 2 from node 3 before it hears from node 2 again.
    let mut effects = Vec::new();
    follower.tick(election, &mut effects);
    let (_, pre_vote) = drain_local_effects(&mut follower, effects, election)
        .into_iter()
        .find(|(to, _)| *to == 3)
        .unwrap();
    let mut effects = Vec::new();
    other.handle_rpc(pre_vote, election, &mut effects);
    let (_, denial) = drain_local_effects(&mut other, effects, election)
        .pop()
        .unwrap();
    let mut effects = Vec::new();
    follower.handle_rpc(denial, election, &mut effects);
    drain_local_effects(&mut follower, effects, election);
    assert_eq!(follower.current_term(), LeaderTerm(2));

    let mut effects = Vec::new();
    follower.handle_rpc(old_heartbeat.clone(), election, &mut effects);
    let (_, rejection) = drain_local_effects(&mut follower, effects, election)
        .pop()
        .unwrap();
    assert!(matches!(
        rejection,
        RaftRpc::AppendEntriesResp {
            term: LeaderTerm(2),
            success: false,
            ..
        }
    ));

    let now = leader.lease_until_ms().unwrap() + 1;
    let heartbeat = read_heartbeat_to_node1(&mut leader, 2, now);
    assert!(matches!((&old_heartbeat, &heartbeat), (
        RaftRpc::AppendEntries { term: LeaderTerm(1), read_ctx: old, .. },
        RaftRpc::AppendEntries { term: LeaderTerm(2), read_ctx: new, .. }
    ) if old == new));
    (leader, follower, rejection, heartbeat, now)
}

#[test]
fn stale_term_rejection_does_not_confirm_a_read_round() {
    let (mut leader, mut follower, rejection, heartbeat, now) = stale_rejection_and_read_round();
    let mut effects = Vec::new();
    leader.handle_rpc(rejection, now, &mut effects);
    let completed = |effect: &RaftEffect| {
        matches!(
            effect,
            RaftEffect::CompleteReadIndex {
                req_id: 2,
                result: Ok(_)
            }
        )
    };
    assert!(
        !effects.iter().any(completed),
        "old heartbeat completed the new ReadIndex"
    );
    assert!(
        leader
            .pending_reads
            .iter()
            .any(|read| read.req_id == 2 && !read.confirmed)
    );

    effects.clear();
    follower.handle_rpc(heartbeat, now, &mut effects);
    let (_, reply) = drain_local_effects(&mut follower, effects, now)
        .pop()
        .unwrap();
    let mut effects = Vec::new();
    leader.handle_rpc(reply, now, &mut effects);
    assert!(effects.iter().any(completed));
}

#[test]
fn stale_term_rejection_does_not_extend_the_lease() {
    let (mut leader, _, rejection, _, now) = stale_rejection_and_read_round();
    let expired = leader.lease_until_ms();
    assert!(expired.is_some_and(|until| until < now));
    leader.handle_rpc(rejection, now, &mut Vec::new());
    assert_eq!(
        leader.lease_until_ms(),
        expired,
        "old heartbeat renewed the lease"
    );
}

#[test]
fn stale_term_append_rejection_does_not_refresh_check_quorum() {
    let (mut leader, _, rejection, _, _) = stale_rejection_and_read_round();
    let elected = leader.leader_elected_ms;
    let timeout = leader.cfg.check_quorum_timeout_ms;
    // Three late stale-term append rejections during the check-quorum window must not
    // refresh `last_ack_ms` and keep an isolated leader in its role past one window.
    for step in 1..=3u64 {
        let t = elected + step * (timeout / 4);
        leader.handle_rpc(rejection.clone(), t, &mut Vec::new());
        leader.tick(t, &mut Vec::new());
        assert_eq!(leader.role(), Role::Leader);
    }
    leader.tick(elected + timeout + 1, &mut Vec::new());
    assert_eq!(
        leader.role(),
        Role::Follower,
        "stale-term append rejections kept an isolated leader past check_quorum_timeout_ms"
    );
}

#[test]
fn stale_term_snapshot_rejection_does_not_refresh_check_quorum() {
    let (mut leader, mut follower, _, _, now) = stale_rejection_and_read_round();
    let old_snap = RaftRpc::InstallSnapshot {
        term: LeaderTerm(1),
        leader_id: leader.id(),
        last_included_index: 1,
        last_included_term: LeaderTerm(1),
        config: leader.config().clone(),
        offset: 0,
        done: true,
        data: Vec::new(),
    };
    let mut effects = Vec::new();
    follower.handle_rpc(old_snap, now, &mut effects);
    let (_, rejection) = drain_local_effects(&mut follower, effects, now)
        .pop()
        .unwrap();
    assert!(matches!(
        rejection,
        RaftRpc::InstallSnapshotResp {
            term: LeaderTerm(2),
            success: false,
            ..
        }
    ));

    let elected = leader.leader_elected_ms;
    let timeout = leader.cfg.check_quorum_timeout_ms;
    for step in 1..=3u64 {
        let t = elected + step * (timeout / 4);
        leader.handle_rpc(rejection.clone(), t, &mut Vec::new());
        leader.tick(t, &mut Vec::new());
        assert_eq!(leader.role(), Role::Leader);
    }
    leader.tick(elected + timeout + 1, &mut Vec::new());
    assert_eq!(
        leader.role(),
        Role::Follower,
        "stale-term snapshot rejections kept an isolated leader past check_quorum_timeout_ms"
    );
}

#[test]
fn continuous_propose_batch_does_not_starve_probe_peer_retries() {
    let heartbeat_ms = 50;
    let (mut node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);

    let mut retry_times_to_node1 = Vec::new();
    let mut now_ms = start_ms;

    // Step by 10 ms for 1,000 ms (20 heartbeat intervals), proposing and ticking every step.
    for step in 1..=100u64 {
        now_ms = start_ms + step * 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(
                vec![format!("k{step}").into_bytes()],
                None,
                now_ms,
                &mut eff,
            )
            .expect("propose_batch on leader");
        node2.tick(now_ms, &mut eff);

        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut to_node1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_node1);

        let append_count = to_node1
            .iter()
            .filter(|rpc| matches!(rpc, RaftRpc::AppendEntries { .. }))
            .count();
        if append_count > 0 {
            retry_times_to_node1.push(now_ms - start_ms);
        }
    }

    // Exactly 20 retries at 50, 100, ..., 1000 ms.
    let expected: Vec<u64> = (1..=20).map(|i| i * heartbeat_ms).collect();
    assert_eq!(
        retry_times_to_node1, expected,
        "continuous propose_batch must not starve heartbeat retries to probe-mode peer 1"
    );
    assert_eq!(
        node2.commit_index(),
        101,
        "all 100 proposals + noop must commit on node 2 + node 3"
    );

    // Now heal node 1 and verify it catches up on the next heartbeat tick.
    now_ms += heartbeat_ms;
    let mut eff = Vec::new();
    node2.tick(now_ms, &mut eff);
    let mut in_flight: VecDeque<(NodeId, RaftRpc)> =
        drain_local_effects(&mut node2, eff, now_ms).into();
    while let Some((to, rpc)) = in_flight.pop_front() {
        let target = match to {
            1 => &mut node1,
            2 => &mut node2,
            3 => &mut node3,
            _ => continue,
        };
        let mut step_eff = Vec::new();
        target.handle_rpc(rpc, now_ms, &mut step_eff);
        in_flight.extend(drain_local_effects(target, step_eff, now_ms));
    }
    assert_eq!(
        node1.last_log_index(),
        node2.commit_index(),
        "node 1 must catch up to leader commit_index once healed"
    );
}

#[test]
fn continuous_propose_batch_keeps_leader_lease_refreshed() {
    let heartbeat_ms = 50;
    let election_min_ms = 200;
    let election_max_ms = 400;
    let (_node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, election_min_ms, election_max_ms, true);

    // Initial lease from the election noop heartbeat is valid.
    let initial_lease = node2
        .lease_until_ms()
        .expect("leader lease should be valid after election noop");
    assert!(initial_lease > start_ms);

    // Step by 10 ms for 1,000 ms (5 election timeouts) under continuous proposals.
    for step in 1..=100u64 {
        let now_ms = start_ms + step * 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(
                vec![format!("v{step}").into_bytes()],
                None,
                now_ms,
                &mut eff,
            )
            .expect("propose_batch on leader");
        node2.tick(now_ms, &mut eff);

        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut to_node1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_node1);

        let lease_until = node2
            .lease_until_ms()
            .expect("leader lease must remain present under continuous writes");
        assert!(
            lease_until > now_ms,
            "leader lease expired at now_ms={now_ms} (lease_until={lease_until}) under continuous writes"
        );
    }

    let final_now = start_ms + 1_000;
    assert!(
        node2.lease_until_ms().unwrap() > final_now + 100,
        "leader lease must have been refreshed near the end of the 1,000 ms window"
    );
}

#[test]
fn continuous_propose_batch_does_not_starve_snapshot_timeout_recovery() {
    let heartbeat_ms = 50;
    let election_min_ms = 150;
    // pipeline_rewind_ms = max(150, 50 * 4) = 200 ms.
    let expected_rewind_ms = 200;
    let (_node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, election_min_ms, 300, false);

    // Commit a few entries on node 2 + node 3 and compact node 2 so node 1 needs a snapshot.
    let mut now_ms = start_ms + 10;
    let mut eff = Vec::new();
    node2
        .propose_batch(vec![b"a".to_vec(), b"b".to_vec()], None, now_ms, &mut eff)
        .expect("propose");
    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    let mut dropped = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

    let compact_idx = node2.applied_index();
    assert!(compact_idx >= 3);
    let mut compact_eff = Vec::new();
    assert!(
        node2
            .compact(compact_idx, b"snap-bytes".to_vec(), &mut compact_eff)
            .expect("compact")
    );
    let _ = drain_local_effects(&mut node2, compact_eff, now_ms);

    // Force node 1's next_index <= snapshot_index (as happens after a conflict reject)
    // and trigger the initial InstallSnapshot on the first heartbeat tick.
    node2.peers.get_mut(&1).unwrap().next_index = 1;
    now_ms = start_ms + heartbeat_ms;
    let mut init_eff = Vec::new();
    node2.tick(now_ms, &mut init_eff);
    let init_rpcs = drain_local_effects(&mut node2, init_eff, now_ms);
    let mut init_to_1 = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, init_rpcs, now_ms, &mut init_to_1);
    assert!(
        init_to_1
            .iter()
            .any(|rpc| matches!(rpc, RaftRpc::InstallSnapshot { .. })),
        "initial InstallSnapshot must be sent to lagging peer 1"
    );
    assert!(
        node2.peers[&1].snapshot_in_flight,
        "peer 1 must now have snapshot_in_flight=true"
    );

    // Drop the initial InstallSnapshot, then drive continuous proposals every 10 ms for 600 ms.
    let snap_sent_ms = now_ms;
    let mut snapshot_retry_offsets = Vec::new();
    for step in 1..=60u64 {
        now_ms = snap_sent_ms + step * 10;
        let mut step_eff = Vec::new();
        node2
            .propose_batch(
                vec![format!("w{step}").into_bytes()],
                None,
                now_ms,
                &mut step_eff,
            )
            .expect("propose_batch");
        node2.tick(now_ms, &mut step_eff);
        let rpcs = drain_local_effects(&mut node2, step_eff, now_ms);
        let mut to_1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_1);
        if to_1
            .iter()
            .any(|rpc| matches!(rpc, RaftRpc::InstallSnapshot { .. }))
        {
            snapshot_retry_offsets.push(now_ms - snap_sent_ms);
        }
    }

    // Snapshot timeout recovery must fire at 200, 400, 600 ms (not starved, and not spammed every 50 ms).
    assert_eq!(
        snapshot_retry_offsets,
        vec![
            expected_rewind_ms,
            expected_rewind_ms * 2,
            expected_rewind_ms * 3
        ],
        "snapshot_in_flight timeout recovery must fire at pipeline_rewind_ms intervals under continuous writes"
    );
}

#[test]
fn propose_conf_change_does_not_starve_heartbeat_retries() {
    let heartbeat_ms = 50;
    let (_node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);

    let mut retry_times_to_node1 = Vec::new();

    // Every 10 ms for 300 ms (6 heartbeat intervals), issue a ConfChange (faster than
    // heartbeat_interval_ms = 50) + tick, committing each ConfChange with node 3.
    for step in 1..=30u64 {
        let now_ms = start_ms + step * 10;
        let mut eff = Vec::new();
        let learner_id = 100 + step;
        node2
            .propose_conf_change(
                ConfChange::AddLearner {
                    node_id: learner_id,
                    addr: dummy_addr(learner_id),
                },
                now_ms,
                &mut eff,
            )
            .expect("propose_conf_change on leader");
        node2.tick(now_ms, &mut eff);

        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut to_node1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_node1);

        if to_node1
            .iter()
            .any(|rpc| matches!(rpc, RaftRpc::AppendEntries { .. }))
        {
            retry_times_to_node1.push(now_ms - start_ms);
        }
    }

    let expected: Vec<u64> = (1..=6).map(|i| i * heartbeat_ms).collect();
    assert_eq!(
        retry_times_to_node1, expected,
        "continuous propose_conf_change must not starve heartbeat retries to probe-mode peer 1"
    );
}

mod snapshot_and_transfer;
