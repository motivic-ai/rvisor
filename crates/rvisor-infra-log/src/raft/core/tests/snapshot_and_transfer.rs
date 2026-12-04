use super::*;

#[test]
fn chunked_install_snapshot_clean_catch_up() {
    let heartbeat_ms = 50;
    let (mut node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);
    node2.cfg.snapshot_chunk_bytes = 1024;

    let mut now_ms = start_ms + 10;
    let mut eff = Vec::new();
    node2
        .propose_batch(vec![b"e1".to_vec(), b"e2".to_vec()], None, now_ms, &mut eff)
        .expect("propose");
    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    let mut dropped = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

    // Compact a 10 KiB + 37 byte snapshot (11 chunks at 1 KiB/chunk).
    let snap_payload: Vec<u8> = (0..(10 * 1024 + 37)).map(|i| (i % 251) as u8).collect();
    let compact_idx = node2.applied_index();
    let mut compact_eff = Vec::new();
    assert!(
        node2
            .compact(compact_idx, snap_payload.clone(), &mut compact_eff)
            .expect("compact")
    );
    let _ = drain_local_effects(&mut node2, compact_eff, now_ms);

    // Append a post-compaction tail entry so follower catches up on BOTH snapshot and tail.
    now_ms += 10;
    let mut tail_eff = Vec::new();
    node2
        .propose_batch(
            vec![b"tail-after-snap".to_vec()],
            None,
            now_ms,
            &mut tail_eff,
        )
        .expect("propose tail");
    let tail_rpcs = drain_local_effects(&mut node2, tail_eff, now_ms);
    pump_leader_and_node3(&mut node2, &mut node3, tail_rpcs, now_ms, &mut dropped);

    // Trigger snapshot streaming to lagging node 1.
    node2.peers.get_mut(&1).unwrap().next_index = 1;
    now_ms = start_ms + heartbeat_ms;
    let mut tick_eff = Vec::new();
    node2.tick(now_ms, &mut tick_eff);

    let mut in_flight: VecDeque<(NodeId, RaftRpc)> =
        drain_local_effects(&mut node2, tick_eff, now_ms).into();
    let mut chunk_count = 0usize;
    let mut installed_snapshots = Vec::new();
    while let Some((to, rpc)) = in_flight.pop_front() {
        if to == 1 && matches!(rpc, RaftRpc::InstallSnapshot { .. }) {
            chunk_count += 1;
        }
        let target = match to {
            1 => &mut node1,
            2 => &mut node2,
            3 => &mut node3,
            _ => continue,
        };
        let mut step_eff = Vec::new();
        target.handle_rpc(rpc, now_ms, &mut step_eff);
        for e in &step_eff {
            if let RaftEffect::InstallLocalSnapshot(s) = e {
                installed_snapshots.push(s.clone());
            }
        }
        in_flight.extend(drain_local_effects(target, step_eff, now_ms));
    }

    assert_eq!(
        chunk_count, 11,
        "expected 11 chunks for 10277 B @ 1024 B/chunk"
    );
    assert_eq!(
        installed_snapshots.len(),
        1,
        "follower must install snapshot exactly once on done=true"
    );
    assert_eq!(
        installed_snapshots[0].data.as_ref(),
        snap_payload.as_slice()
    );
    assert_eq!(node1.snapshot_index(), compact_idx);
    assert_eq!(node1.last_log_index(), node2.last_log_index());
    assert_eq!(node1.commit_index(), node2.commit_index());
}

#[test]
fn chunked_install_snapshot_recovers_from_dropped_duplicate_and_out_of_order_chunks() {
    let heartbeat_ms = 50;
    let election_min_ms = 150;
    let (mut node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, election_min_ms, 300, false);
    node2.cfg.snapshot_chunk_bytes = 1024;

    let mut now_ms = start_ms + 10;
    let mut eff = Vec::new();
    node2
        .propose_batch(vec![b"x".to_vec(), b"y".to_vec()], None, now_ms, &mut eff)
        .expect("propose");
    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    let mut dropped = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

    let snap_payload: Vec<u8> = (0..(5 * 1024)).map(|i| ((i * 7) % 256) as u8).collect();
    let compact_idx = node2.applied_index();
    let mut compact_eff = Vec::new();
    assert!(
        node2
            .compact(compact_idx, snap_payload.clone(), &mut compact_eff)
            .expect("compact")
    );
    let _ = drain_local_effects(&mut node2, compact_eff, now_ms);

    node2.peers.get_mut(&1).unwrap().next_index = 1;
    now_ms = start_ms + heartbeat_ms;
    let mut tick_eff = Vec::new();
    node2.tick(now_ms, &mut tick_eff);
    let first_rpcs = drain_local_effects(&mut node2, tick_eff, now_ms);

    // Extract chunk 0 (offset=0) and deliver it to node 1.
    let chunk0 = first_rpcs
        .iter()
        .find(|(to, rpc)| *to == 1 && matches!(rpc, RaftRpc::InstallSnapshot { .. }))
        .expect("chunk 0")
        .1
        .clone();
    let mut n1_eff = Vec::new();
    node1.handle_rpc(chunk0.clone(), now_ms, &mut n1_eff);
    let resp0 = drain_local_effects(&mut node1, n1_eff, now_ms);
    assert!(matches!(
        resp0.as_slice(),
        [(
            2,
            RaftRpc::InstallSnapshotResp {
                success: true,
                match_index: 0,
                next_offset: 1024,
                ..
            }
        )]
    ));

    // 1) Inject a duplicate of chunk 0 -> follower must reply with next_offset=1024 without duplicating data.
    let mut dup_eff = Vec::new();
    node1.handle_rpc(chunk0.clone(), now_ms, &mut dup_eff);
    let dup_resp = drain_local_effects(&mut node1, dup_eff, now_ms);
    assert!(matches!(
        dup_resp.as_slice(),
        [(
            2,
            RaftRpc::InstallSnapshotResp {
                success: true,
                match_index: 0,
                next_offset: 1024,
                ..
            }
        )]
    ));

    // 2) Inject an out-of-order chunk (offset=3072) -> follower must reply with next_offset=1024.
    let ooo_chunk = RaftRpc::InstallSnapshot {
        term: node2.current_term(),
        leader_id: 2,
        last_included_index: compact_idx,
        last_included_term: node2.snapshot_term(),
        config: node2.snapshot_config().clone(),
        offset: 3072,
        done: false,
        data: snap_payload[3072..4096].to_vec(),
    };
    let mut ooo_eff = Vec::new();
    node1.handle_rpc(ooo_chunk, now_ms, &mut ooo_eff);
    let ooo_resp = drain_local_effects(&mut node1, ooo_eff, now_ms);
    assert!(matches!(
        ooo_resp.as_slice(),
        [(
            2,
            RaftRpc::InstallSnapshotResp {
                success: true,
                match_index: 0,
                next_offset: 1024,
                ..
            }
        )]
    ));

    // 3) Deliver resp0 to leader -> leader sends chunk 1 (offset=1024), which we DROP!
    let mut l_eff = Vec::new();
    node2.handle_rpc(resp0[0].1.clone(), now_ms, &mut l_eff);
    let dropped_chunk1 = drain_local_effects(&mut node2, l_eff, now_ms);
    assert!(dropped_chunk1.iter().any(|(to, rpc)| {
        *to == 1
            && matches!(
                rpc,
                RaftRpc::InstallSnapshot {
                    offset: 1024,
                    done: false,
                    ..
                }
            )
    }));
    assert!(node2.peers[&1].snapshot_in_flight);

    // 4) Advance time past pipeline_rewind_ms so leader retries from offset 1024, then pump to completion.
    now_ms += 250;
    let mut retry_eff = Vec::new();
    node2.tick(now_ms, &mut retry_eff);
    let mut in_flight: VecDeque<(NodeId, RaftRpc)> =
        drain_local_effects(&mut node2, retry_eff, now_ms).into();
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

    assert_eq!(node1.snapshot_index(), compact_idx);
    assert_eq!(
        node1.snapshot_data.as_deref(),
        Some(snap_payload.as_slice()),
        "reassembled snapshot must be byte-exact after drop, dup, and out-of-order chunks"
    );
}

#[test]
fn chunked_install_snapshot_superseding_compaction_resets_partial_buffer() {
    let heartbeat_ms = 50;
    let (mut node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);
    node2.cfg.snapshot_chunk_bytes = 1024;

    let mut now_ms = start_ms + 10;
    let mut eff = Vec::new();
    node2
        .propose_batch(vec![b"a".to_vec()], None, now_ms, &mut eff)
        .expect("propose");
    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    let mut dropped = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

    // First compaction at idx1.
    let snap1: Vec<u8> = vec![0x11; 4096];
    let idx1 = node2.applied_index();
    let mut c1_eff = Vec::new();
    assert!(node2.compact(idx1, snap1, &mut c1_eff).expect("compact 1"));
    let _ = drain_local_effects(&mut node2, c1_eff, now_ms);

    // Deliver chunk 0 of snap1 to node 1, then deliver its ACK back to leader (sending chunk 1).
    node2.peers.get_mut(&1).unwrap().next_index = 1;
    now_ms = start_ms + heartbeat_ms;
    let mut t1 = Vec::new();
    node2.tick(now_ms, &mut t1);
    let r1 = drain_local_effects(&mut node2, t1, now_ms);
    let chunk0_s1 = r1
        .iter()
        .find(|(to, rpc)| *to == 1 && matches!(rpc, RaftRpc::InstallSnapshot { .. }))
        .expect("chunk 0 snap1")
        .1
        .clone();
    let mut n1_eff = Vec::new();
    node1.handle_rpc(chunk0_s1, now_ms, &mut n1_eff);
    let ack0_s1 = drain_local_effects(&mut node1, n1_eff, now_ms);
    assert!(node1.pending_snapshot.is_some());

    // Before completing snap1, leader commits another entry and compacts to idx2 > idx1 with snap2!
    now_ms += 10;
    let mut p2 = Vec::new();
    node2
        .propose_batch(vec![b"b".to_vec()], None, now_ms, &mut p2)
        .expect("propose 2");
    let p2_rpcs = drain_local_effects(&mut node2, p2, now_ms);
    pump_leader_and_node3(&mut node2, &mut node3, p2_rpcs, now_ms, &mut dropped);

    let snap2: Vec<u8> = (0..5000).map(|i| (0xA0 ^ (i % 64)) as u8).collect();
    let idx2 = node2.applied_index();
    assert!(idx2 > idx1);
    let mut c2_eff = Vec::new();
    assert!(
        node2
            .compact(idx2, snap2.clone(), &mut c2_eff)
            .expect("compact 2")
    );
    let _ = drain_local_effects(&mut node2, c2_eff, now_ms);

    // Now deliver the stale ACK for snap1 chunk 0 to leader -> leader must reset to snap2 offset 0
    // and stream snap2 to completion, cleanly replacing node1's partial buffer for snap1.
    let mut in_flight: VecDeque<(NodeId, RaftRpc)> = ack0_s1.into();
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

    assert_eq!(node1.snapshot_index(), idx2);
    assert!(node1.pending_snapshot.is_none());
    assert_eq!(
        node1.snapshot_data.as_deref(),
        Some(snap2.as_slice()),
        "superseding compaction must cleanly replace partial buffer with snap2"
    );
}

#[test]
fn persisted_snapshot_index_waits_for_on_persisted_on_compact_and_install_snapshot() {
    let cluster = ClusterConfig::voters_only(vec![
        (1, dummy_addr(1)),
        (2, dummy_addr(2)),
        (3, dummy_addr(3)),
    ]);

    // Recovered snapshot starts already durable.
    let recovered_core = RaftCore::new(
        test_config(1, 50, 150, 300, false),
        cluster.clone(),
        RecoveredState {
            hard_state: HardState {
                term: LeaderTerm(2),
                voted_for: None,
            },
            snapshot: Some(Snapshot {
                last_included_index: 7,
                last_included_term: LeaderTerm(2),
                config: cluster.clone(),
                data: Arc::from(b"recovered".as_slice()),
            }),
            entries: Vec::new(),
        },
        0,
    );
    assert_eq!(recovered_core.snapshot_index(), 7);
    assert_eq!(recovered_core.persisted_snapshot_index(), 7);

    let heartbeat_ms = 50;
    let (mut node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);

    let now_ms = start_ms + 10;
    let mut eff = Vec::new();
    node2
        .propose_batch(vec![b"k1".to_vec(), b"k2".to_vec()], None, now_ms, &mut eff)
        .expect("propose");
    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    let mut dropped = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

    // 1. Local compact(): snapshot_index advances immediately, persisted_snapshot_index waits.
    let compact_idx = node2.applied_index();
    assert!(compact_idx > 0);
    assert_eq!(node2.persisted_snapshot_index(), 0);
    let mut compact_eff = Vec::new();
    assert!(
        node2
            .compact(compact_idx, b"snap-v1".to_vec(), &mut compact_eff)
            .expect("compact")
    );
    assert_eq!(node2.snapshot_index(), compact_idx);
    assert_eq!(
        node2.persisted_snapshot_index(),
        0,
        "persisted_snapshot_index must not advance before on_persisted"
    );
    let compact_pid = compact_eff
        .iter()
        .find_map(|e| match e {
            RaftEffect::Persist(req) if req.snapshot.is_some() => Some(req.persist_id),
            _ => None,
        })
        .expect("compact must emit snapshot Persist");
    assert_eq!(
        node2.in_flight_snapshot_persist(compact_idx),
        Some(compact_pid)
    );
    assert_eq!(node2.in_flight_snapshot_persist(compact_idx + 1), None);
    let mut ack_eff = Vec::new();
    node2.on_persisted(
        PersistAck {
            persist_id: compact_pid,
        },
        now_ms,
        &mut ack_eff,
    );
    assert_eq!(node2.persisted_snapshot_index(), compact_idx);
    assert_eq!(node2.in_flight_snapshot_persist(compact_idx), None);

    // 2. Follower on_install_snapshot(): persisted_snapshot_index waits for snapshot persist_id
    //    even if an earlier non-snapshot persist is still in flight.
    let mut pre_eff = Vec::new();
    node1.handle_rpc(
        RaftRpc::RequestVote {
            term: node2.current_term(),
            candidate_id: 2,
            last_log_index: compact_idx,
            last_log_term: node2.current_term(),
            force: false,
        },
        now_ms,
        &mut pre_eff,
    );
    let earlier_pid = pre_eff
        .iter()
        .find_map(|e| match e {
            RaftEffect::Persist(req) => Some(req.persist_id),
            _ => None,
        })
        .expect("RequestVote must emit HardState Persist");

    let mut install_eff = Vec::new();
    node1.handle_rpc(
        RaftRpc::InstallSnapshot {
            term: node2.current_term(),
            leader_id: 2,
            last_included_index: compact_idx,
            last_included_term: node2.snapshot_term(),
            config: cluster,
            offset: 0,
            done: true,
            data: b"snap-v1".to_vec(),
        },
        now_ms,
        &mut install_eff,
    );
    assert_eq!(node1.snapshot_index(), compact_idx);
    assert_eq!(
        node1.persisted_snapshot_index(),
        0,
        "follower persisted_snapshot_index must stay 0 before snapshot on_persisted"
    );

    // Acknowledging the earlier non-snapshot persist must not advance persisted_snapshot_index.
    let mut n1_ack1 = Vec::new();
    node1.on_persisted(
        PersistAck {
            persist_id: earlier_pid,
        },
        now_ms,
        &mut n1_ack1,
    );
    assert_eq!(node1.persisted_snapshot_index(), 0);

    let install_pid = install_eff
        .iter()
        .find_map(|e| match e {
            RaftEffect::Persist(req) if req.snapshot.is_some() => Some(req.persist_id),
            _ => None,
        })
        .expect("InstallSnapshot must emit snapshot Persist");
    assert!(install_pid > earlier_pid);
    assert_eq!(
        node1.in_flight_snapshot_persist(compact_idx),
        Some(install_pid)
    );
    let mut n1_ack2 = Vec::new();
    node1.on_persisted(
        PersistAck {
            persist_id: install_pid,
        },
        now_ms,
        &mut n1_ack2,
    );
    assert_eq!(node1.persisted_snapshot_index(), compact_idx);
}

fn pump_all_three(
    node1: &mut RaftCore,
    node2: &mut RaftCore,
    node3: &mut RaftCore,
    initial_rpcs: Vec<(NodeId, RaftRpc)>,
    now_ms: u64,
) {
    let mut in_flight: VecDeque<(NodeId, RaftRpc)> = initial_rpcs.into();
    while let Some((to, rpc)) = in_flight.pop_front() {
        let target = match to {
            1 => &mut *node1,
            2 => &mut *node2,
            3 => &mut *node3,
            _ => continue,
        };
        let mut eff = Vec::new();
        target.handle_rpc(rpc, now_ms, &mut eff);
        in_flight.extend(drain_local_effects(target, eff, now_ms));
    }
}

#[test]
fn stopped_leader_auto_transfers_to_caught_up_healthy_voter() {
    let (_node1, mut node2, mut node3, now_ms) =
        elect_node2_with_node1_dropped(25, 100, 200, false);

    // Node 3 has already replied healthy (`stopped: false`) and is caught up.
    let mut eff = Vec::new();
    node2.on_state_machine_stopped(node2.last_log_index() + 1, now_ms, &mut eff);

    assert_eq!(node2.lead_transferee(), Some(3));
    assert!(
        eff.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                to: 3,
                rpc: RaftRpc::TimeoutNow { .. }
            }
        )),
        "stopped leader must immediately emit TimeoutNow to caught-up healthy voter 3"
    );

    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    let mut dropped_for_1 = Vec::new();
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped_for_1);

    assert_eq!(node3.role(), Role::Leader);
    assert_eq!(node2.role(), Role::Follower);
    assert!(node3.current_term() > LeaderTerm(1));

    // New healthy leader can commit and apply a new proposal.
    let mut prop_eff = Vec::new();
    let assigned = node3
        .propose_batch(
            vec![b"after-transfer".to_vec()],
            None,
            now_ms,
            &mut prop_eff,
        )
        .expect("new healthy leader must accept proposals");
    let prop_rpcs = drain_local_effects(&mut node3, prop_eff, now_ms);
    pump_leader_and_node3(
        &mut node2,
        &mut node3,
        prop_rpcs,
        now_ms,
        &mut dropped_for_1,
    );
    assert!(node3.applied_index() >= assigned[0].0);
}

#[test]
fn stopped_leader_replicates_lagging_healthy_voter_then_transfers() {
    let (mut node1, mut node2, mut node3, start_ms) =
        elect_node2_with_node1_dropped(25, 100, 200, false);
    let mut now_ms = start_ms + 10;

    // Commit two entries on node 2 + node 3 while node 1 is lagging behind.
    let mut eff = Vec::new();
    node2
        .propose_batch(vec![b"e1".to_vec(), b"e2".to_vec()], None, now_ms, &mut eff)
        .unwrap();
    let rpcs = drain_local_effects(&mut node2, eff, now_ms);
    pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut Vec::new());

    // Mark node 3 as stopped and node 1 as healthy-but-lagging (match_index = 0).
    let term = node2.current_term();
    node2.handle_rpc(
        RaftRpc::AppendEntriesResp {
            term,
            from: 3,
            success: true,
            match_index: node2.last_log_index(),
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
            read_ctx: node2.read_ctx_seq,
            stopped: true,
        },
        now_ms,
        &mut Vec::new(),
    );
    node2.handle_rpc(
        RaftRpc::AppendEntriesResp {
            term,
            from: 1,
            success: false,
            match_index: 0,
            conflict_term: LeaderTerm(0),
            conflict_index: 1,
            read_ctx: node2.read_ctx_seq,
            stopped: false,
        },
        now_ms,
        &mut Vec::new(),
    );
    // Clear inflight on node 1 to simulate idle lagging peer before leader stops.
    node2.peers.get_mut(&1).unwrap().inflight_rpcs = 0;

    now_ms += 10;
    let mut stop_eff = Vec::new();
    node2.on_state_machine_stopped(node2.last_log_index(), now_ms, &mut stop_eff);
    assert_eq!(node2.lead_transferee(), Some(1));
    assert!(
        !stop_eff.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                rpc: RaftRpc::TimeoutNow { .. },
                ..
            }
        )),
        "must not emit TimeoutNow before lagging voter 1 catches up"
    );
    assert!(
        stop_eff.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                to: 1,
                rpc: RaftRpc::AppendEntries { .. }
            }
        )),
        "must replicate missing entries to lagging healthy voter 1"
    );

    let rpcs = drain_local_effects(&mut node2, stop_eff, now_ms);
    pump_all_three(&mut node1, &mut node2, &mut node3, rpcs, now_ms);

    assert_eq!(node1.role(), Role::Leader);
    assert_eq!(node2.role(), Role::Follower);
    assert!(
        node1.commit_index() >= node2.commit_index(),
        "new leader must have committed at least all entries from the old leader"
    );
}

#[test]
fn stopped_follower_winning_election_waits_for_healthy_reply_then_transfers() {
    let cluster = ClusterConfig::voters_only(vec![
        (1, dummy_addr(1)),
        (2, dummy_addr(2)),
        (3, dummy_addr(3)),
    ]);
    let mut node2 = RaftCore::new(
        test_config(2, 25, 100, 200, false),
        cluster.clone(),
        RecoveredState::default(),
        0,
    );
    let mut node3 = RaftCore::new(
        test_config(3, 25, 100, 200, false),
        cluster,
        RecoveredState::default(),
        0,
    );
    // Node 2 is already stopped before winning the election.
    node2.stopped_at = Some(1);

    let elect_ms = node2.next_deadline_ms().max(100);
    let mut eff = Vec::new();
    node2.tick(elect_ms, &mut eff);
    let rpcs = drain_local_effects(&mut node2, eff, elect_ms);

    // Drive ONLY the vote phase (PreVote + RequestVote) without delivering AppendEntriesResp.
    let mut in_flight: VecDeque<(NodeId, RaftRpc)> = rpcs.into();
    let mut held_appends = Vec::new();
    while let Some((to, rpc)) = in_flight.pop_front() {
        match (to, &rpc) {
            (3, RaftRpc::AppendEntries { .. }) => {
                held_appends.push(rpc);
            }
            (3, _) => {
                let mut e = Vec::new();
                node3.handle_rpc(rpc, elect_ms, &mut e);
                in_flight.extend(drain_local_effects(&mut node3, e, elect_ms));
            }
            (2, _) => {
                let mut e = Vec::new();
                node2.handle_rpc(rpc, elect_ms, &mut e);
                in_flight.extend(drain_local_effects(&mut node2, e, elect_ms));
            }
            _ => {}
        }
    }

    assert_eq!(node2.role(), Role::Leader);
    assert_eq!(
        node2.lead_transferee(),
        None,
        "newly elected stopped leader must not transfer before hearing a healthy reply"
    );
    assert!(!held_appends.is_empty());

    // A stopped reply from voter 1 must NOT trigger transfer.
    let mut s_eff = Vec::new();
    node2.handle_rpc(
        RaftRpc::AppendEntriesResp {
            term: node2.current_term(),
            from: 1,
            success: true,
            match_index: node2.last_log_index(),
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
            read_ctx: node2.read_ctx_seq,
            stopped: true,
        },
        elect_ms,
        &mut s_eff,
    );
    assert_eq!(node2.lead_transferee(), None);
    assert!(!s_eff.iter().any(|e| matches!(
        e,
        RaftEffect::SendRpc {
            rpc: RaftRpc::TimeoutNow { .. },
            ..
        }
    )));

    // Deliver the held AppendEntries to healthy node 3 and pump -> node 3 replies healthy
    // and node 2 immediately transfers leadership to node 3.
    let initial: Vec<(NodeId, RaftRpc)> = held_appends.into_iter().map(|r| (3, r)).collect();
    pump_leader_and_node3(&mut node2, &mut node3, initial, elect_ms, &mut Vec::new());
    assert_eq!(node3.role(), Role::Leader);
    assert_eq!(node2.role(), Role::Follower);
}

#[test]
fn stopped_leader_all_voters_stopped_or_unreachable_does_not_ping_pong() {
    let (_node1, mut node2, _node3, start_ms) = elect_node2_with_node1_dropped(25, 100, 200, false);
    let term = node2.current_term();

    // Voter 3 reports stopped; voter 1 is unreachable (never replies).
    node2.handle_rpc(
        RaftRpc::AppendEntriesResp {
            term,
            from: 3,
            success: true,
            match_index: node2.last_log_index(),
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
            read_ctx: node2.read_ctx_seq,
            stopped: true,
        },
        start_ms,
        &mut Vec::new(),
    );

    let mut stop_eff = Vec::new();
    node2.on_state_machine_stopped(1, start_ms, &mut stop_eff);
    assert_eq!(node2.lead_transferee(), None);
    assert!(!stop_eff.iter().any(|e| matches!(
        e,
        RaftEffect::SendRpc {
            rpc: RaftRpc::TimeoutNow { .. },
            ..
        }
    )));

    // Advance across several heartbeat and election intervals with voter 3 still replying stopped.
    let mut now_ms = start_ms;
    for _ in 0..10 {
        now_ms += 25;
        let mut tick_eff = Vec::new();
        node2.tick(now_ms, &mut tick_eff);
        assert!(
            !tick_eff.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    rpc: RaftRpc::TimeoutNow { .. },
                    ..
                }
            )),
            "must never send TimeoutNow when no healthy voter exists"
        );
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 3,
                success: true,
                match_index: node2.last_log_index(),
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: true,
            },
            now_ms,
            &mut Vec::new(),
        );
    }
    assert_eq!(node2.role(), Role::Leader);
    assert_eq!(node2.current_term(), term);
    assert_eq!(node2.lead_transferee(), None);
}

#[test]
fn stopped_leader_auto_transfer_fallback_on_target_stopped_and_timeout() {
    // Subcase A: chosen auto-transfer target reports stopped -> falls back to other healthy voter.
    {
        let (_node1, mut node2, _node3, start_ms) =
            elect_node2_with_node1_dropped(25, 100, 200, false);
        let term = node2.current_term();
        // Both node 1 and node 3 prove healthy in current term; node 3 has higher match_index.
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 1,
                success: true,
                match_index: 0,
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: false,
            },
            start_ms,
            &mut Vec::new(),
        );
        let mut stop_eff = Vec::new();
        node2.on_state_machine_stopped(1, start_ms, &mut stop_eff);
        assert_eq!(node2.lead_transferee(), Some(3));

        // Node 3 now reports stopped -> must abort transfer to 3 and switch to 1.
        let mut resp_eff = Vec::new();
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 3,
                success: true,
                match_index: node2.last_log_index(),
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: true,
            },
            start_ms + 10,
            &mut resp_eff,
        );
        assert_eq!(node2.lead_transferee(), Some(1));
    }

    // Subcase B: chosen target times out -> falls back to other healthy voter, then stops
    // after exhausting all voters in this term (no infinite TimeoutNow loop).
    {
        let (_node1, mut node2, _node3, start_ms) =
            elect_node2_with_node1_dropped(25, 100, 200, false);
        let term = node2.current_term();
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 1,
                success: true,
                match_index: node2.last_log_index(),
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: false,
            },
            start_ms,
            &mut Vec::new(),
        );

        // Equal match_index -> tie-break picks smaller voter ID (node 1).
        let mut stop_eff = Vec::new();
        node2.on_state_machine_stopped(1, start_ms, &mut stop_eff);
        assert_eq!(node2.lead_transferee(), Some(1));

        // Advance past election_timeout_max_ms (200 ms) without node 1 taking over.
        let t1 = start_ms + 200;
        let mut tick1 = Vec::new();
        node2.tick(t1, &mut tick1);
        assert_eq!(
            node2.lead_transferee(),
            Some(3),
            "timeout on voter 1 must fall back to proven-healthy voter 3"
        );
        assert!(tick1.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                to: 3,
                rpc: RaftRpc::TimeoutNow { .. }
            }
        )));

        // Keep quorum alive so check_quorum does not step down, and advance past voter 3's timeout.
        node2.peers.get_mut(&3).unwrap().last_ack_ms = t1 + 100;
        let t2 = t1 + 200;
        let mut tick2 = Vec::new();
        node2.tick(t2, &mut tick2);
        assert_eq!(
            node2.lead_transferee(),
            None,
            "after every healthy voter has been tried in this term, auto-transfer must stop"
        );
        assert!(!tick2.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                rpc: RaftRpc::TimeoutNow { .. },
                ..
            }
        )));

        // Subsequent ticks must emit zero TimeoutNow RPCs in the same term.
        let mut tick3 = Vec::new();
        node2.tick(t2 + 50, &mut tick3);
        assert_eq!(node2.lead_transferee(), None);
        assert!(!tick3.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                rpc: RaftRpc::TimeoutNow { .. },
                ..
            }
        )));
    }
}

#[test]
fn stopped_follower_ignores_timeout_now() {
    let (_node1, _node2, mut node3, now_ms) = elect_node2_with_node1_dropped(25, 100, 200, false);
    node3.stopped_at = Some(1);
    let term = node3.current_term();

    for rpc_term in [term, LeaderTerm(term.0 + 1)] {
        let mut eff = Vec::new();
        node3.handle_rpc(
            RaftRpc::TimeoutNow {
                term: rpc_term,
                from: 2,
            },
            now_ms,
            &mut eff,
        );
        assert_eq!(node3.role(), Role::Follower);
        assert_eq!(node3.current_term(), term);
        assert!(eff.is_empty(), "stopped follower must ignore TimeoutNow");
    }
}
