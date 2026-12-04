use super::*;

#[test]
fn raft_3node_dict_scan_leader_follower_stale_and_no_log_append() {
    let cluster = RaftDataCluster::start_3node("dict-scan", WalDurability::Fdatasync, 50_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .expect("follower");

    let mut leader_cli = cluster.replicas[&leader_id].client();
    let mut follower_cli = cluster.replicas[&follower_id].client();

    let dict = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "raft", "scan"))
        .unwrap();
    let mut expected: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut to_delete: Vec<Vec<u8>> = Vec::new();
    for i in 0..50u32 {
        let prefix = if i % 2 == 0 { "a/" } else { "b/" };
        let k = format!("{prefix}{i:03}").into_bytes();
        let v = format!("raft-value-{i:03}-0123456789abcdef0123456789").into_bytes();
        leader_cli
            .dict_put(dict.object_id, &[(k.as_slice(), v.as_slice())], true)
            .unwrap();
        if i % 5 == 0 {
            to_delete.push(k);
        } else {
            expected.push((k, v));
        }
    }
    leader_cli
        .dict_delete(dict.object_id, &to_delete, true)
        .unwrap();
    expected.sort_by(|a, b| a.0.cmp(&b.0));

    let commit_before = cluster.replicas[&leader_id].raft.commit_index();
    let applied_before = cluster.replicas[&leader_id].raft.applied_index();
    cluster.wait_all_applied(commit_before, Duration::from_secs(30));

    // Helper to walk all pages on a given client.
    let walk = |cli: &mut DataClient, stale_ok: bool| -> Vec<(Vec<u8>, u64, Vec<u8>)> {
        let mut out = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            let page = cli
                .dict_scan(dict.object_id, b"", after.as_deref(), 15, 20, stale_ok)
                .expect("dict_scan");
            assert_eq!(page.live_len, expected.len() as u64);
            for e in &page.entries {
                out.push((e.key.clone(), e.value_len, e.preview.clone()));
            }
            if page.done {
                break;
            }
            after = Some(page.entries.last().unwrap().key.clone());
        }
        out
    };

    // 1. Leader serves non-stale DictScan.
    let leader_rows = walk(&mut leader_cli, false);
    assert_eq!(leader_rows.len(), expected.len());
    for ((got_k, got_len, got_prev), (exp_k, exp_v)) in leader_rows.iter().zip(&expected) {
        assert_eq!(got_k, exp_k);
        assert_eq!(*got_len, exp_v.len() as u64);
        assert_eq!(got_prev.as_slice(), &exp_v[..20]);
    }

    // 2. Follower rejects non-stale DictScan with NotLeader naming the leader.
    let err = follower_cli
        .dict_scan(dict.object_id, b"", None, 15, 20, false)
        .unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { leader_addr: ref hint, .. } if hint == &leader_addr),
        "expected NotLeader({leader_addr}) from follower, got {err:?}"
    );

    // 3. Follower answers DictScan under FLAG_STALE_OK.
    let follower_rows = walk(&mut follower_cli, true);
    assert_eq!(follower_rows, leader_rows);

    // 4. Nothing was appended to the Raft log by any of the DictScan calls.
    assert_eq!(
        cluster.replicas[&leader_id].raft.commit_index(),
        commit_before,
        "DictScan must not append to the Raft log"
    );
    assert_eq!(
        cluster.replicas[&leader_id].raft.applied_index(),
        applied_before
    );
    for rep in cluster.replicas.values() {
        assert_eq!(rep.raft.commit_index(), commit_before);
        assert_eq!(rep.raft.applied_index(), applied_before);
    }
}

#[test]
fn raft_open_object_and_object_scan_read_routing_and_failover() {
    let mut cluster = RaftDataCluster::start_3node("obj-scan", WalDurability::InMemory, 10_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let follower_id = cluster
        .replicas
        .keys()
        .copied()
        .find(|&id| id != leader_id)
        .expect("follower");

    let mut leader_cli = cluster.replicas[&leader_id].client();
    let d1 = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "raft-ns",
            "a-dict",
        ))
        .expect("create dict");
    leader_cli
        .dict_put(
            d1.object_id,
            &[(&b"k1"[..], &b"v1"[..]), (&b"k2"[..], &b"v2"[..])],
            true,
        )
        .expect("dict_put");
    let q1 = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "raft-ns",
            "b-queue",
        ))
        .expect("create queue");
    leader_cli
        .queue_put_batch(q1.object_id, &[&b"m1"[..]], true)
        .expect("queue_put");
    let _c1 = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "raft-ns",
            "c-ctr",
        ))
        .expect("create counter");

    let idx_before_reads = cluster.replicas[&leader_id].raft.last_index();
    cluster.wait_all_applied(idx_before_reads, Duration::from_secs(15));

    // Leader answers both OpenObject and ObjectScan, and neither appends to the Raft log.
    let opened = leader_cli
        .open_object("raft-ns", "a-dict", Some(ObjectKind::Dict))
        .expect("leader open_object");
    assert!(!opened.created);
    assert_eq!(opened.object_id, d1.object_id);

    let scanned = leader_cli
        .object_scan("raft-ns", None, "", None, 10)
        .expect("leader object_scan");
    assert!(scanned.done);
    assert_eq!(scanned.entries.len(), 3);
    assert_eq!(scanned.entries[0].name, "a-dict");
    assert_eq!(scanned.entries[0].count, 2);
    assert_eq!(scanned.entries[1].name, "b-queue");
    assert_eq!(scanned.entries[1].count, 1);
    assert_eq!(scanned.entries[2].name, "c-ctr");
    assert_eq!(scanned.entries[2].count, 0);

    assert_eq!(
        cluster.replicas[&leader_id].raft.last_index(),
        idx_before_reads,
        "OpenObject and ObjectScan must not append to the Raft log"
    );

    // Follower refuses both without FLAG_STALE_OK (NotLeader), and answers both with FLAG_STALE_OK.
    let mut follower_cli = cluster.replicas[&follower_id].client();
    assert!(matches!(
        follower_cli.open_object("raft-ns", "a-dict", None),
        Err(DataError::NotLeader { .. })
    ));
    assert!(matches!(
        follower_cli.object_scan("raft-ns", None, "", None, 10),
        Err(DataError::NotLeader { .. })
    ));

    let stale_open = follower_cli
        .open_object_with_flags("raft-ns", "a-dict", None, FLAG_STALE_OK)
        .expect("follower stale_ok open_object");
    assert_eq!(stale_open, opened);
    let stale_scan = follower_cli
        .object_scan_with_flags("raft-ns", None, "", None, 10, FLAG_STALE_OK)
        .expect("follower stale_ok object_scan");
    assert_eq!(stale_scan, scanned);

    assert_eq!(
        cluster.replicas[&leader_id].raft.last_index(),
        idx_before_reads,
        "stale reads must not append to the Raft log"
    );

    // Kill leader, elect a new leader, and verify both reads answer the same without appending.
    drop(leader_cli);
    drop(follower_cli);
    cluster.kill_node(leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader_id))
        .expect("new leader after failover");
    let mut new_leader_cli = cluster.replicas[&new_leader_id].client();
    let idx_after_election = cluster.replicas[&new_leader_id].raft.last_index();

    let after_open = new_leader_cli
        .open_object("raft-ns", "a-dict", Some(ObjectKind::Dict))
        .expect("new leader open_object");
    assert_eq!(after_open, opened);
    let after_scan = new_leader_cli
        .object_scan("raft-ns", None, "", None, 10)
        .expect("new leader object_scan");
    assert_eq!(after_scan, scanned);

    assert_eq!(
        cluster.replicas[&new_leader_id].raft.last_index(),
        idx_after_election,
        "reads on new leader must not append to the Raft log"
    );
}

#[test]
fn raft_3node_queue_peek_leader_follower_stale_and_failover() {
    use rvisor_infra_data::QueuePeekState;

    let mut cluster =
        RaftDataCluster::start_3node("queue-peek-raft", WalDurability::Fdatasync, 60_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .expect("follower");

    let mut leader_cli = cluster.replicas[&leader_id].client();
    let q = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "raft-peek", "q"))
        .unwrap()
        .object_id;

    let payloads: Vec<Vec<u8>> = (0..12u32)
        .map(|i| format!("raft-msg-{i:02}").into_bytes())
        .collect();
    leader_cli
        .queue_put_batch_with_max_wait(q, &payloads, 0, true)
        .unwrap();

    // Claim 3 messages into in_flight on the leader (delivery state stays leader-only).
    let deliveries = leader_cli
        .queue_get(q, "raft-worker-1", 3, 0, 30_000, false)
        .unwrap();
    assert_eq!(deliveries.len(), 3);

    let applied_before = cluster.replicas[&leader_id].raft.applied_index();
    cluster.wait_all_applied(applied_before, Duration::from_secs(10));

    // 1. Leader serves QueuePeek with live delivery state, matching QueueStats.
    let leader_stats = leader_cli.queue_stats(q).unwrap();
    let mut after = None;
    let mut leader_entries = Vec::new();
    loop {
        let page = leader_cli.queue_peek(q, after, 5, 64, false).unwrap();
        assert_eq!(
            (page.queued, page.in_flight),
            (leader_stats.queued, leader_stats.in_flight)
        );
        if let Some(last) = page.entries.last() {
            after = Some(last.seq);
        }
        leader_entries.extend(page.entries);
        if page.done {
            break;
        }
    }
    assert_eq!(leader_entries.len(), 12);
    for (i, e) in leader_entries.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        assert_eq!(e.preview, payloads[i]);
        if i < 3 {
            assert_eq!(e.state, QueuePeekState::InFlight);
            assert_eq!(e.consumer_id, "raft-worker-1");
            assert_eq!(e.attempts, 1);
            assert!(e.visible_at_ms > 0);
        } else {
            assert_eq!(e.state, QueuePeekState::Waiting);
            assert!(e.consumer_id.is_empty());
            assert_eq!(e.attempts, 0);
            assert_eq!(e.visible_at_ms, 0);
        }
    }

    // 2. Follower refuses QueuePeek without FLAG_STALE_OK (NotLeader).
    let mut follower_cli = cluster.replicas[&follower_id].client();
    let err = follower_cli.queue_peek(q, None, 10, 64, false).unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { .. }),
        "expected NotLeader from follower without FLAG_STALE_OK, got {err:?}"
    );

    // 3. Follower answers QueuePeek with FLAG_STALE_OK; because delivery state stays on the
    //    leader, every committed message is reported as Waiting with attempts=0 and in_flight=0.
    let stale_page = follower_cli.queue_peek(q, None, 50, 64, true).unwrap();
    assert!(stale_page.done);
    assert_eq!((stale_page.queued, stale_page.in_flight), (12, 0));
    assert_eq!(stale_page.entries.len(), 12);
    for (i, e) in stale_page.entries.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        assert_eq!(e.state, QueuePeekState::Waiting);
        assert_eq!(e.attempts, 0);
        assert_eq!(e.visible_at_ms, 0);
        assert!(e.consumer_id.is_empty());
        assert_eq!(e.preview, payloads[i]);
    }

    // 4. QueuePeek must not append anything to the Raft log on any node.
    assert_eq!(
        cluster.replicas[&leader_id].raft.applied_index(),
        applied_before,
        "QueuePeek appended to leader Raft log"
    );
    assert_eq!(
        cluster.replicas[&follower_id].raft.applied_index(),
        applied_before,
        "QueuePeek appended to follower Raft log"
    );

    // 5. Kill the leader and verify a full walk on the new leader returns all 12 messages cleanly.
    drop(leader_cli);
    drop(follower_cli);
    cluster.kill_node(leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), Some(leader_id))
        .expect("new leader elected");

    let mut new_cli = cluster.replicas[&new_leader_id].client();
    let mut after = None;
    let mut failover_entries = Vec::new();
    loop {
        let page = new_cli.queue_peek(q, after, 4, 64, false).unwrap();
        assert_eq!((page.queued, page.in_flight), (12, 0));
        if let Some(last) = page.entries.last() {
            after = Some(last.seq);
        }
        failover_entries.extend(page.entries);
        if page.done {
            break;
        }
    }
    assert_eq!(failover_entries.len(), 12);
    for (i, e) in failover_entries.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        assert_eq!(e.state, QueuePeekState::Waiting);
        assert_eq!(e.preview, payloads[i]);
    }
}

fn run_follower_queue_counts_scenario(with_snapshot_provider: bool) {
    let mode_label = if with_snapshot_provider {
        "snapshot"
    } else {
        "incremental"
    };
    let def = DataServiceConfig::default();
    let cluster = RaftDataCluster::start_3node_with_mode(
        &format!("follower-queue-counts-{mode_label}"),
        WalDurability::InMemory,
        50_000,
        def.raft_compact_bytes,
        def.raft_compact_entries,
        def.raft_compact_trailing_entries,
        def.raft_max_snapshot_bytes,
        false,
        with_snapshot_provider,
        |_| {},
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .unwrap();

    let mut lcli = cluster.replicas[&leader_id].client();
    let mut fcli = cluster.replicas[&follower_id].client();

    let assert_follower_consistent =
        |fcli: &mut DataClient, ns: &str, name: &str, qid: u64, prev: Option<&QueueStatsResp>| {
            let st = stale_queue_stats(fcli, qid);
            assert_eq!(
                st.total_enqueued,
                st.queued + st.in_flight + st.total_acked + st.total_expired,
                "[{mode_label}/{name}] conservation violated: {st:?}"
            );
            if let Some(p) = prev {
                assert!(
                    st.total_acked >= p.total_acked,
                    "[{mode_label}/{name}] total_acked decreased: prev={p:?} now={st:?}"
                );
                assert!(
                    st.total_expired >= p.total_expired,
                    "[{mode_label}/{name}] total_expired decreased: prev={p:?} now={st:?}"
                );
            }
            let peek = fcli.queue_peek(qid, None, 50, 64, true).unwrap();
            assert!(peek.done);
            assert_eq!(
                (peek.queued, peek.in_flight),
                (st.queued, st.in_flight),
                "[{mode_label}/{name}] QueuePeek counts disagree with QueueStats: peek=({}, {}) stats={st:?}",
                peek.queued,
                peek.in_flight
            );
            assert_eq!(
                peek.entries.len() as u64,
                st.queued + st.in_flight,
                "[{mode_label}/{name}] QueuePeek entries disagree with QueueStats"
            );
            let scan = fcli
                .object_scan_with_flags(ns, Some(ObjectKind::Queue), name, None, 10, FLAG_STALE_OK)
                .unwrap();
            let row = scan
                .entries
                .iter()
                .find(|e| e.name == name)
                .expect("queue present in ObjectScan");
            assert_eq!(
                row.count,
                st.queued + st.in_flight,
                "[{mode_label}/{name}] ObjectScan count {} disagrees with QueueStats {st:?}",
                row.count
            );
            st
        };

    // Variant 1: put with max_wait_ms, deliver on leader inside wait, advance clock past
    // wait, read follower stats/peek/scan, ack on leader, wait for follower to apply, read
    // follower again.
    let q_ack = lcli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "fc-ns", "q-ack"))
        .unwrap()
        .object_id;
    lcli.queue_put_batch_with_max_wait(q_ack, &[b"deliver-then-ack".as_slice()], 500, true)
        .unwrap();
    let put_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(put_idx, Duration::from_secs(5));

    let delivered = lcli.queue_get(q_ack, "c1", 1, 0, 30_000, false).unwrap();
    assert_eq!(delivered.len(), 1);

    // Advance past max_wait_ms (500) while delivery is in flight on the leader.
    cluster.clock.advance_ms(600);
    let fst1 = assert_follower_consistent(&mut fcli, "fc-ns", "q-ack", q_ack, None);

    // Leader acks the in-flight delivery and commits WAL_CMD_QUEUE_ACK_SEQS.
    let acked = lcli
        .queue_ack(q_ack, &[delivered[0].delivery_id], true)
        .unwrap();
    assert_eq!(acked, 1);
    let ack_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(ack_idx, Duration::from_secs(5));

    let fst2 = assert_follower_consistent(&mut fcli, "fc-ns", "q-ack", q_ack, Some(&fst1));
    assert_eq!(
        (
            fst1.queued,
            fst1.in_flight,
            fst1.total_enqueued,
            fst1.total_acked,
            fst1.total_expired
        ),
        (1, 0, 1, 0, 0),
        "[{mode_label}/q-ack] follower must not locally expire waiting entry: {fst1:?}"
    );
    assert!(fst1.oldest_queued_age.is_some());
    assert_eq!(
        (
            fst2.queued,
            fst2.in_flight,
            fst2.total_enqueued,
            fst2.total_acked,
            fst2.total_expired
        ),
        (0, 0, 1, 1, 0),
        "[{mode_label}/q-ack] unexpected counts after ack applied: {fst2:?}"
    );
    assert_eq!(fst2.oldest_queued_age, None);

    // Variant 2: undelivered message with max_wait_ms; clock passes wait; follower reads
    // before leader ticks; leader ticks and commits WAL_CMD_QUEUE_EXPIRE_SEQS; follower
    // applies and reads again (never double-counted, monotonic, consistent).
    let q_exp = lcli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "fc-ns", "q-exp"))
        .unwrap()
        .object_id;
    lcli.queue_put_batch_with_max_wait(q_exp, &[b"expire-me".as_slice()], 500, true)
        .unwrap();
    let put_exp_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(put_exp_idx, Duration::from_secs(5));

    cluster.clock.advance_ms(600);
    let est1 = assert_follower_consistent(&mut fcli, "fc-ns", "q-exp", q_exp, None);

    // Leader ticks and commits WAL_CMD_QUEUE_EXPIRE_SEQS.
    cluster.replicas[&leader_id].service.tick_reaper();
    let exp_idx = cluster.replicas[&leader_id].raft.commit_index();
    assert!(
        exp_idx > put_exp_idx,
        "leader tick must commit expire record"
    );
    cluster.wait_all_applied(exp_idx, Duration::from_secs(5));

    let est2 = assert_follower_consistent(&mut fcli, "fc-ns", "q-exp", q_exp, Some(&est1));
    assert_eq!(
        (
            est1.queued,
            est1.in_flight,
            est1.total_enqueued,
            est1.total_acked,
            est1.total_expired
        ),
        (1, 0, 1, 0, 0),
        "[{mode_label}/q-exp] follower must report queued until leader expire arrives: {est1:?}"
    );
    assert!(est1.oldest_queued_age.is_some());
    assert_eq!(
        (
            est2.queued,
            est2.in_flight,
            est2.total_enqueued,
            est2.total_acked,
            est2.total_expired
        ),
        (0, 0, 1, 0, 1),
        "[{mode_label}/q-exp] unexpected counts after expire applied: {est2:?}"
    );
    assert_eq!(est2.oldest_queued_age, None);
}

#[test]
fn raft_3node_follower_queue_counts_consistent_and_monotonic_across_ack_and_expiry() {
    run_follower_queue_counts_scenario(true);
}

#[test]
fn raft_3node_follower_queue_counts_incremental_replay_consistent_and_monotonic() {
    run_follower_queue_counts_scenario(false);
}

#[test]
fn raft_3node_deposed_leader_in_flight_removed_on_ack_and_expire_replay() {
    let def = DataServiceConfig::default();
    // Use RaftDataLog::new (no snapshot provider) so sync_from_log applies new leader records
    // incrementally via replay_from onto the deposed leader's live queues without snapshot
    // replacement, and disable the background reaper for deterministic timing.
    let cluster = RaftDataCluster::start_3node_with_mode(
        "deposed-leader-inflight",
        WalDurability::InMemory,
        80_000,
        def.raft_compact_bytes,
        def.raft_compact_entries,
        def.raft_compact_trailing_entries,
        def.raft_max_snapshot_bytes,
        false,
        false,
        |_| {},
    );
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let target_leader_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != old_leader_id)
        .unwrap();

    let mut old_cli = cluster.replicas[&old_leader_id].client();
    let q_ack = old_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "dep-ns",
            "q-ack",
        ))
        .unwrap()
        .object_id;
    let q_exp = old_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "dep-ns",
            "q-exp",
        ))
        .unwrap()
        .object_id;

    // Put one expiring-wait and one unlimited-wait message into q_ack, and one expiring-wait
    // message into q_exp, then claim all of them into in_flight on the old leader with a 1_000ms
    // visibility lease.
    old_cli
        .queue_put_batch_with_max_wait(q_ack, &[b"ack-wait".as_slice()], 500, true)
        .unwrap();
    old_cli
        .queue_put_batch_with_max_wait(q_ack, &[b"ack-nolimit".as_slice()], 0, true)
        .unwrap();
    old_cli
        .queue_put_batch_with_max_wait(q_exp, &[b"exp-wait".as_slice()], 500, true)
        .unwrap();
    let old_ack_del = old_cli
        .queue_get(q_ack, "old-c", 2, 0, 1_000, false)
        .unwrap();
    assert_eq!(old_ack_del.len(), 2);
    let old_exp_del = old_cli
        .queue_get(q_exp, "old-c", 1, 0, 1_000, false)
        .unwrap();
    assert_eq!(old_exp_del.len(), 1);

    let pre_idx = cluster.replicas[&old_leader_id].raft.commit_index();
    cluster.wait_all_applied(pre_idx, Duration::from_secs(5));

    // Depose the old leader without restarting via planned leadership transfer.
    let new_leader_id = cluster.replicas[&old_leader_id]
        .raft_log
        .transfer_leadership(Some(target_leader_id), Duration::from_secs(5))
        .expect("transfer leadership");
    assert_ne!(new_leader_id, old_leader_id);
    let elected = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("new leader ready");
    assert_eq!(elected, new_leader_id);

    // New leader delivers & acks both messages in q_ack.
    let mut new_cli = cluster.replicas[&new_leader_id].client();
    let new_got = new_cli
        .queue_get(q_ack, "new-c", 2, 0, 5_000, false)
        .unwrap();
    assert_eq!(new_got.len(), 2);
    let new_dids: Vec<u64> = new_got.iter().map(|d| d.delivery_id).collect();
    assert_eq!(new_cli.queue_ack(q_ack, &new_dids, true).unwrap(), 2);

    // Advance past max_wait_ms (500) while still inside old leader's 1_000ms visibility lease,
    // and let the new leader expire q_exp's message and replicate WAL_CMD_QUEUE_EXPIRE_SEQS.
    cluster.clock.advance_ms(600);
    cluster.replicas[&new_leader_id].service.tick_reaper();
    let new_exp_st = new_cli.queue_stats(q_exp).unwrap();
    assert_eq!((new_exp_st.queued, new_exp_st.total_expired), (0, 1));

    let post_idx = cluster.replicas[&new_leader_id].raft.commit_index();
    cluster.wait_all_applied(post_idx, Duration::from_secs(5));

    // Advance past the deposed leader's old 1_000ms visibility lease deadline.
    cluster.clock.advance_ms(600);

    // Query the deposed leader under FLAG_STALE_OK for stats, peek, and object scan.
    let dep_ack_st = stale_queue_stats(&mut old_cli, q_ack);
    assert_eq!(
        (
            dep_ack_st.queued,
            dep_ack_st.in_flight,
            dep_ack_st.total_enqueued,
            dep_ack_st.total_acked,
            dep_ack_st.total_expired,
            dep_ack_st.total_redelivered,
        ),
        (0, 0, 2, 2, 0, 0),
        "deposed leader must remove acked in-flight entries instead of requeuing or expiring them: {dep_ack_st:?}"
    );
    let dep_ack_peek = old_cli.queue_peek(q_ack, None, 10, 64, true).unwrap();
    assert!(dep_ack_peek.done);
    assert_eq!((dep_ack_peek.queued, dep_ack_peek.in_flight), (0, 0));
    assert!(dep_ack_peek.entries.is_empty());

    let dep_exp_st = stale_queue_stats(&mut old_cli, q_exp);
    assert_eq!(
        (
            dep_exp_st.queued,
            dep_exp_st.in_flight,
            dep_exp_st.total_enqueued,
            dep_exp_st.total_acked,
            dep_exp_st.total_expired,
            dep_exp_st.total_redelivered,
        ),
        (0, 0, 1, 0, 1, 0),
        "deposed leader must remove expired in-flight entry once without requeuing or double-counting: {dep_exp_st:?}"
    );
    let dep_exp_peek = old_cli.queue_peek(q_exp, None, 10, 64, true).unwrap();
    assert!(dep_exp_peek.done);
    assert_eq!((dep_exp_peek.queued, dep_exp_peek.in_flight), (0, 0));
    assert!(dep_exp_peek.entries.is_empty());

    let dep_scan = old_cli
        .object_scan_with_flags(
            "dep-ns",
            Some(ObjectKind::Queue),
            "",
            None,
            10,
            FLAG_STALE_OK,
        )
        .unwrap();
    assert_eq!(dep_scan.entries.len(), 2);
    for row in &dep_scan.entries {
        assert_eq!(row.count, 0, "deposed leader ObjectScan row {row:?}");
    }
}
