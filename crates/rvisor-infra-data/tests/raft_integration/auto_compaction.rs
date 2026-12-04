use super::*;

#[test]
fn raft_auto_compaction_bounds_retained_log_on_leader_and_followers() {
    let mut cluster = RaftDataCluster::start_3node_with_compact(
        "auto-compact-bound",
        WalDurability::Fdatasync,
        100_000,
        8 * 1024, // 8 KiB applied-bytes threshold
        40,       // 40 applied-entries threshold
        8,        // 8 trailing entries
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let followers: Vec<NodeId> = cluster
        .replicas
        .keys()
        .copied()
        .filter(|&id| id != leader_id)
        .collect();
    assert_eq!(followers.len(), 2);

    let mut cli = cluster.replicas[&leader_id].client();

    // Open a session and create all primitives (Dict, Counter, Ring, Queue, Lock, ephemeral Dict).
    let (session_id, _) = cli.open_session(600_000, "auto-compact-sess").unwrap();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ac", "kv"))
        .unwrap();
    let eph_dict = cli
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "ac",
            session_id,
        ))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ac", "cnt"))
        .unwrap();
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "ac", "rng"))
        .unwrap();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "ac", "q"))
        .unwrap();
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ac", "lck"))
        .unwrap();

    cli.dict_put(
        eph_dict.object_id,
        &[(b"ep".to_vec(), b"alive".to_vec())],
        true,
    )
    .unwrap();

    let mut last_fencing = 0u64;
    let mut peak_retained_by_node: HashMap<NodeId, usize> = HashMap::new();
    let mut acked_count = 0usize;

    // Continuous write workload across Dict, Counter, Ring, Queue, Lock, and Sessions.
    let total_rounds = 60u32;
    for i in 0..total_rounds {
        let val = vec![b'a' + (i % 26) as u8; 512];
        cli.dict_put(
            dict.object_id,
            &[(format!("k-{i:03}").into_bytes(), val)],
            true,
        )
        .unwrap();
        cli.counter_add(ctr.object_id, 3, true).unwrap();
        cli.ring_append_batch(
            ring.object_id,
            &[format!("ring-msg-{i:03}").as_bytes()],
            true,
        )
        .unwrap();
        cli.queue_put_batch(
            queue.object_id,
            &[format!("q-item-{i:03}").as_bytes()],
            true,
        )
        .unwrap();

        if i % 10 == 0 {
            let grant = cli
                .lock_acquire(
                    lock.object_id,
                    "auto-holder",
                    LockMode::Exclusive,
                    30_000,
                    0,
                )
                .unwrap();
            assert!(grant.fencing_token > last_fencing);
            last_fencing = grant.fencing_token;
            cli.lock_release(lock.object_id, "auto-holder", grant.fencing_token)
                .unwrap();
            cli.heartbeat_session(session_id, 600_000).unwrap();

            let dels = cli
                .queue_get(queue.object_id, "consumer", 1, 0, 30_000, false)
                .unwrap();
            assert_eq!(dels.len(), 1);
            assert_eq!(
                cli.queue_ack(queue.object_id, &[dels[0].delivery_id], true)
                    .unwrap(),
                1
            );
            acked_count += 1;

            // Give the 25 ms background reaper on leader + followers a chance to run mid-workload.
            thread::sleep(Duration::from_millis(40));
        }

        for (&nid, rep) in &cluster.replicas {
            let retained = rep.raft.replay_from(1).unwrap().len();
            let entry = peak_retained_by_node.entry(nid).or_insert(0);
            *entry = (*entry).max(retained);
        }
    }

    let final_commit = cluster.replicas[&leader_id].raft.commit_index();
    assert!(
        final_commit >= 240,
        "expected >= 240 committed entries, got {final_commit}"
    );
    cluster.wait_all_applied(final_commit, Duration::from_secs(15));

    // Wait for automatic compaction on BOTH leader AND both followers (no manual compact_up_to!).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let all_compacted = cluster
            .replicas
            .values()
            .all(|r| r.raft.snapshot_index() > 0 && r.raft.replay_from(1).unwrap().len() <= 50);
        if all_compacted {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for automatic compaction on all 3 nodes: {:?}",
            cluster
                .replicas
                .iter()
                .map(|(&id, r)| (
                    id,
                    r.raft.applied_index(),
                    r.raft.snapshot_index(),
                    r.raft.replay_from(1).unwrap().len()
                ))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Assert peak retained Raft log entries stayed bounded well below total committed entries
    // on every replica (leader AND followers).
    for (&nid, &peak) in &peak_retained_by_node {
        assert!(
            (peak as u64) < final_commit / 2,
            "node {nid} peak retained entries ({peak}) was not bounded below half of total committed ({final_commit})"
        );
    }

    // Restart one follower from disk (snapshot + tail), write a post-restart tail, then fail over
    // by killing the old leader and verify every single primitive + session recovered accurately!
    let restarted_id = followers[0];
    cluster.restart_node(restarted_id);

    // Wait for restarted node to recover from snapshot + tail.
    cluster.wait_all_applied(final_commit, Duration::from_secs(15));
    assert!(
        cluster.replicas[&restarted_id].raft.snapshot_index() > 0,
        "restarted node {restarted_id} should have recovered snapshot_index > 0 from disk"
    );

    // Write post-restart tail entries so recovery tests snapshot + tail together.
    cli.dict_put(
        dict.object_id,
        &[(b"post-restart".to_vec(), b"tail-val".to_vec())],
        true,
    )
    .unwrap();
    cli.counter_add(ctr.object_id, 100, true).unwrap();
    cli.ring_append_batch(ring.object_id, &[b"ring-post-restart".as_slice()], true)
        .unwrap();
    let post_commit = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(post_commit, Duration::from_secs(15));

    // Kill the old leader and verify the new leader serves exact state.
    drop(cli);
    cluster.kill_node(leader_id);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader_id))
        .expect("new leader elected after old leader kill");
    let mut new_cli = cluster.replicas[&new_leader].client();

    let d_items = new_cli
        .dict_get(
            dict.object_id,
            &[
                b"k-000".as_slice(),
                b"k-059".as_slice(),
                b"post-restart".as_slice(),
            ],
            false,
        )
        .unwrap();
    assert_eq!(d_items[0].as_ref().map(|it| it.value.len()), Some(512));
    assert_eq!(d_items[1].as_ref().map(|it| it.value.len()), Some(512));
    assert_eq!(
        d_items[2].as_ref().map(|it| it.value.as_slice()),
        Some(b"tail-val".as_slice())
    );

    let eph_items = new_cli
        .dict_get(eph_dict.object_id, &[b"ep".as_slice()], false)
        .unwrap();
    assert_eq!(
        eph_items[0].as_ref().map(|it| it.value.as_slice()),
        Some(b"alive".as_slice())
    );

    assert_eq!(
        new_cli.counter_get(ctr.object_id, false).unwrap(),
        i64::from(total_rounds) * 3 + 100
    );

    let ring_resp = new_cli
        .ring_fetch(ring.object_id, "r1", 0, 100, 1024 * 1024, 0)
        .unwrap();
    assert_eq!(ring_resp.items.len(), total_rounds as usize + 1);
    assert_eq!(ring_resp.items[0].payload, b"ring-msg-000");
    assert_eq!(
        ring_resp.items.last().unwrap().payload,
        b"ring-post-restart"
    );

    let q_stats = new_cli.queue_stats(queue.object_id).unwrap();
    assert_eq!(q_stats.queued, (total_rounds as usize - acked_count) as u64);

    let post_grant = new_cli
        .lock_acquire(
            lock.object_id,
            "post-holder",
            LockMode::Exclusive,
            30_000,
            0,
        )
        .unwrap();
    assert!(
        post_grant.fencing_token > last_fencing,
        "fencing token must stay strictly monotonic across auto-compaction + failover ({} <= {})",
        post_grant.fencing_token,
        last_fencing
    );
}

#[test]
fn raft_auto_compaction_lagging_follower_install_snapshot_catchup() {
    let mut cluster = RaftDataCluster::start_3node_with_compact(
        "auto-compact-catchup",
        WalDurability::Fdatasync,
        200_000,
        4 * 1024, // 4 KiB applied-bytes threshold
        25,       // 25 applied-entries threshold
        4,        // 4 trailing entries
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let lagging_id = cluster
        .replicas
        .keys()
        .copied()
        .find(|&id| id != leader_id)
        .expect("at least one follower");

    let mut cli = cluster.replicas[&leader_id].client();

    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "lag", "kv"))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "lag", "cnt"))
        .unwrap();
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "lag", "rng"))
        .unwrap();

    cli.dict_put(dict.object_id, &[(b"init".to_vec(), b"v0".to_vec())], true)
        .unwrap();
    let init_commit = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(init_commit, Duration::from_secs(15));

    // Partition the lagging follower so it misses all subsequent writes and automatic compaction.
    cluster.replicas[&lagging_id].raft.set_partitioned(true);
    let lagging_pre_idx = cluster.replicas[&lagging_id].raft.applied_index();

    for i in 0..40u32 {
        let val = vec![b'x'; 256];
        cli.dict_put(
            dict.object_id,
            &[(format!("miss-{i:02}").into_bytes(), val)],
            true,
        )
        .unwrap();
        cli.counter_add(ctr.object_id, 5, true).unwrap();
        cli.ring_append_batch(ring.object_id, &[format!("m-{i:02}").as_bytes()], true)
            .unwrap();
    }

    // Wait for ALL non-partitioned voters (both leader and healthy follower) to auto-compact past
    // `lagging_pre_idx`. Waiting only for the leader races if the partitioned follower returns
    // with a higher term, causes the leader to step down, and the uncompacted healthy follower
    // wins the election and catches up the lagging follower via plain AppendEntries.
    let deadline = Instant::now() + Duration::from_secs(10);
    let min_healthy_snap_idx = loop {
        let min_snap = cluster
            .replicas
            .iter()
            .filter(|&(&id, _)| id != lagging_id)
            .map(|(_, rep)| rep.raft.snapshot_index())
            .min()
            .unwrap_or(0);
        if min_snap > lagging_pre_idx + 20 {
            break min_snap;
        }
        assert!(
            Instant::now() < deadline,
            "healthy voters did not all auto-compact past lagging follower (min_snap={min_snap}, lagging={lagging_pre_idx})"
        );
        thread::sleep(Duration::from_millis(25));
    };

    // Append post-compaction tail writes so catch-up exercises BOTH InstallSnapshot and tail.
    cli.dict_put(
        dict.object_id,
        &[(b"tail-key".to_vec(), b"tail-val".to_vec())],
        true,
    )
    .unwrap();
    cli.counter_add(ctr.object_id, 7, true).unwrap();
    let tail_commit = cluster.replicas[&leader_id].raft.commit_index();
    assert!(tail_commit > min_healthy_snap_idx);

    // Heal partition; lagging follower must catch up via InstallSnapshot + tail without loss/duplication.
    cluster.replicas[&lagging_id].raft.set_partitioned(false);
    cluster.wait_all_applied(tail_commit, Duration::from_secs(15));
    // Poll briefly for `snapshot_index()` publication in case `applied_index` was observed before
    // `publish_status()` stored `persisted_snapshot_index` on weakly ordered architectures.
    let snap_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got_snap = cluster.replicas[&lagging_id].raft.snapshot_index();
        if got_snap >= min_healthy_snap_idx {
            break;
        }
        assert!(
            Instant::now() < snap_deadline,
            "lagging follower should have installed snapshot >= {min_healthy_snap_idx}, got {got_snap}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Fail over from whichever voter currently leads to verify the caught-up follower has exact
    // state (no lost or duplicated writes).
    drop(cli);
    let current_leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader before failover");
    cluster.kill_node(current_leader);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(current_leader))
        .expect("new leader after failover");
    let mut new_cli = cluster.replicas[&new_leader].client();

    assert_eq!(
        new_cli.counter_get(ctr.object_id, false).unwrap(),
        40 * 5 + 7
    );
    let got = new_cli
        .dict_get(
            dict.object_id,
            &[
                b"init".as_slice(),
                b"miss-00".as_slice(),
                b"miss-39".as_slice(),
                b"tail-key".as_slice(),
            ],
            false,
        )
        .unwrap();
    assert_eq!(
        got[0].as_ref().map(|it| it.value.as_slice()),
        Some(b"v0".as_slice())
    );
    assert_eq!(got[1].as_ref().map(|it| it.value.len()), Some(256));
    assert_eq!(got[2].as_ref().map(|it| it.value.len()), Some(256));
    assert_eq!(
        got[3].as_ref().map(|it| it.value.as_slice()),
        Some(b"tail-val".as_slice())
    );

    let ring_resp = new_cli
        .ring_fetch(ring.object_id, "r1", 0, 100, 1024 * 1024, 0)
        .unwrap();
    assert_eq!(ring_resp.items.len(), 40);
    assert_eq!(ring_resp.items[0].payload, b"m-00");
    assert_eq!(ring_resp.items[39].payload, b"m-39");
}

#[test]
fn raft_auto_compaction_disabled_when_zero_and_single_node_noop() {
    // Single-node local WAL must be a no-op for Raft compaction.
    let single = DataService::in_memory();
    assert!(!single.maybe_compact_raft_log());

    let cluster = RaftDataCluster::start_3node_with_compact(
        "auto-compact-disabled",
        WalDurability::InMemory,
        300_000,
        0,  // 0 disables automatic compaction completely
        10, // ignored when raft_compact_bytes == 0
        2,
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let mut cli = cluster.replicas[&leader_id].client();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "dis", "kv"))
        .unwrap();

    for i in 0..40u32 {
        cli.dict_put(
            dict.object_id,
            &[(format!("k-{i}").into_bytes(), vec![b'z'; 512])],
            true,
        )
        .unwrap();
    }
    let commit = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit, Duration::from_secs(10));

    // Allow multiple 25 ms reaper ticks to elapse.
    thread::sleep(Duration::from_millis(150));

    for (&nid, rep) in &cluster.replicas {
        assert_eq!(
            rep.raft.snapshot_index(),
            0,
            "node {nid} should not auto-compact when raft_compact_bytes == 0"
        );
    }
}

#[test]
fn estimated_snapshot_bytes_matches_encoded_snapshot_across_all_primitives() {
    use rvisor_infra_data::LockMode;

    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("start server")
        .spawn();
    let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

    let (session_id, _) = cli.open_session(60_000, "est-sess").unwrap();
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "est", "ring"))
        .unwrap();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "est", "queue"))
        .unwrap();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "est", "dict"))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "est", "ctr"))
        .unwrap();
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "est", "lock"))
        .unwrap();
    let fut = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "est", "fut"))
        .unwrap();

    // Populate all primitives with durable mutations so they are logged in the snapshot.
    let item_a = vec![b'r'; 512];
    let item_b = vec![b'q'; 768];
    cli.ring_append_batch(
        ring.object_id,
        &[item_a.as_slice(), item_b.as_slice()],
        true,
    )
    .unwrap();
    let _ = cli
        .ring_fetch(ring.object_id, "reader-alpha", 0, 1, 64 * 1024, 0)
        .unwrap();

    cli.queue_put_batch(
        queue.object_id,
        &[item_a.as_slice(), item_b.as_slice()],
        true,
    )
    .unwrap();
    // Leave one item in-flight and one ready.
    let _ = cli
        .queue_get(queue.object_id, "worker-1", 1, 0, 30_000, false)
        .unwrap();

    cli.dict_put(
        dict.object_id,
        &[
            (b"k1".to_vec(), vec![b'd'; 1024]),
            (b"k2".to_vec(), vec![b'e'; 256]),
        ],
        true,
    )
    .unwrap();
    cli.dict_delete(dict.object_id, &[b"k2".as_slice()], true)
        .unwrap();

    cli.counter_add(ctr.object_id, 42, true).unwrap();
    cli.lock_acquire(lock.object_id, "holder-1", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    cli.future_resolve(fut.object_id, fut.write_token, false, 0, b"resolved-body")
        .unwrap();
    let _ = cli
        .future_subscribe(fut.object_id, fut.read_token, "sub-1", 0)
        .unwrap();

    let est = svc.estimated_snapshot_bytes();
    let encoded = svc
        .encode_snapshot(42, LeaderTerm(3))
        .expect("encode snapshot");
    let actual = encoded.len();
    let diff = est.abs_diff(actual);
    assert!(
        diff <= 256,
        "estimated_snapshot_bytes ({est}) drifted too far from actual ({actual}), diff={diff}"
    );

    // Verify wire compatibility by restoring into a fresh DataService.
    let restored = DataService::in_memory();
    let (idx, term) = restored.restore_snapshot(&encoded).expect("restore");
    assert_eq!(idx, 42);
    assert_eq!(term, LeaderTerm(3));
    assert_eq!(restored.estimated_snapshot_bytes(), est);

    let _ = cli.close_session(session_id);
    drop(cli);
    drop(server);
}

#[test]
fn raft_auto_compaction_skips_oversized_state_without_churn_and_resumes_when_shrunk() {
    let max_snap_bytes: u64 = 8 * 1024 * 1024; // explicit 8 MiB ceiling for fast deterministic test
    let cluster = RaftDataCluster::start_3node_with_compact_and_max_snapshot(
        "auto-compact-oversized",
        WalDurability::InMemory,
        300_000,
        8 * 1024 * 1024, // 8 MiB byte trigger (triggers once live ring > max_snap_bytes)
        200,             // 200 entries trigger (fires after delete + small dict writes)
        8,               // 8 trailing entries
        max_snap_bytes,
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let initial_term = cluster.replicas[&leader_id].raft.leader_term();

    let mut cli = cluster.replicas[&leader_id].client();

    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ovr", "big-ring");
    ring_req.max_bytes = 32 * 1024 * 1024;
    ring_req.capacity = 200_000;
    let ring = cli.create_or_open(&ring_req).unwrap();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ovr", "small-kv"))
        .unwrap();

    // Push ~9.6 MiB into the ring (> max_snap_bytes = 8 MiB) in 64 KiB batches.
    let payload = vec![b'x'; 1024];
    let batch: Vec<&[u8]> = vec![payload.as_slice(); 64];
    for _ in 0..150u32 {
        cli.ring_append_batch(ring.object_id, &batch, true)
            .expect("ring append should succeed without leader churn");
    }

    let commit_big = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_big, Duration::from_secs(30));

    // Confirm all 3 nodes report estimated_snapshot_bytes > max_snap_bytes.
    for (&nid, rep) in &cluster.replicas {
        let est = rep
            .raft
            .query_state(|sm| sm.service().estimated_snapshot_bytes())
            .expect("query_state");
        assert!(
            est as u64 > max_snap_bytes,
            "node {nid} expected est ({est}) > max_snap_bytes ({max_snap_bytes})"
        );
    }

    // Let multiple reaper ticks fire while live state exceeds max_snap_bytes and continue
    // issuing writes; leadership must stay completely stable (no spin-retry stalls/elections).
    for i in 0..10u32 {
        thread::sleep(Duration::from_millis(40));
        cli.dict_put(
            dict.object_id,
            &[(format!("probe-{i}").into_bytes(), b"ok".to_vec())],
            true,
        )
        .expect("probe write while oversized should not hit NotLeader");
    }

    assert_eq!(
        cluster.replicas[&leader_id].raft.leader_term(),
        initial_term,
        "leadership term must not churn while live state exceeds max_snap_bytes"
    );
    assert!(
        cluster.replicas[&leader_id].raft.is_leader(),
        "initial leader must remain leader"
    );

    // Now delete the oversized ring so live state shrinks well below max_snap_bytes.
    assert!(cli.delete_object(ring.object_id).unwrap());

    // Write enough small dict entries to exceed the 200-entry compaction trigger after the
    // oversized pre-check backoff (2s) elapses.
    for i in 0..80u32 {
        cli.dict_put(
            dict.object_id,
            &[(format!("after-{i:03}").into_bytes(), b"small".to_vec())],
            true,
        )
        .unwrap();
    }
    let commit_after = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_after, Duration::from_secs(15));

    // Wait past the 2s pre-check backoff so automatic compaction resumes on all 3 nodes.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let all_compacted = cluster
            .replicas
            .values()
            .all(|rep| rep.raft.snapshot_index() >= commit_big);
        if all_compacted {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for auto-compaction to resume after state shrank below max_snap_bytes; snap_indices={:?}",
            cluster
                .replicas
                .iter()
                .map(|(&id, r)| (id, r.raft.snapshot_index(), r.raft.applied_index()))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Verify data integrity of the remaining small dict after compaction.
    let got = cli
        .dict_get(dict.object_id, &[b"after-079".as_slice()], false)
        .unwrap();
    assert_eq!(
        got[0].as_ref().map(|it| it.value.as_slice()),
        Some(b"small".as_slice())
    );
}

/// Planned explicit leadership transfer (`RaftDataLog::transfer_leadership(Some(target_id), ...)`)
/// for node evacuation: target becomes leader, old leader steps down and redirects to target,
/// committed writes survive intact, and lock fencing tokens remain strictly monotonic (`t2 > t1`).
#[test]
fn raft_explicit_transfer_leadership_for_evacuation() {
    let cluster = RaftDataCluster::start_3node("explicit-transfer", WalDurability::InMemory, 1_000);
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let target_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != old_leader_id)
        .expect("follower target");

    let mut old_cli = cluster.replicas[&old_leader_id].client();
    let ctr = old_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "evac", "hits"))
        .expect("create counter")
        .object_id;
    let lock_obj = old_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "evac", "lease"))
        .expect("create lock")
        .object_id;

    assert_eq!(old_cli.counter_add(ctr, 10, true).expect("counter_add"), 10);
    let g1 = old_cli
        .lock_acquire(lock_obj, "holder-1", LockMode::Exclusive, 5_000, 0)
        .expect("acquire lock on old leader");
    let t1 = g1.fencing_token;

    let transferred = cluster.replicas[&old_leader_id]
        .raft_log
        .transfer_leadership(Some(target_id), Duration::from_secs(2))
        .expect("transfer_leadership to explicit target");
    assert_eq!(transferred, target_id);

    // Wait briefly for target's leader status and ReadIndex barrier to settle.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if cluster.replicas[&target_id].raft_log.is_leader()
            && !cluster.replicas[&old_leader_id].raft_log.is_leader()
            && cluster.replicas[&target_id].raft_log.read_index().is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cluster.replicas[&target_id].raft_log.is_leader(),
        "target node {target_id} should be leader after transfer"
    );
    assert!(
        !cluster.replicas[&old_leader_id].raft_log.is_leader(),
        "old leader node {old_leader_id} should have stepped down"
    );

    // Old leader must reject writes with NotLeader pointing to target.
    let target_addr = cluster.replicas[&target_id].client_addr.clone();
    match old_cli.counter_add(ctr, 1, true) {
        Err(DataError::NotLeader { leader_addr, .. }) => {
            assert_eq!(leader_addr, target_addr);
        }
        other => panic!("expected NotLeader redirect to {target_addr}, got {other:?}"),
    }

    // New leader has all prior writes and accepts new writes & strictly monotonic lock leases.
    let mut target_cli = cluster.replicas[&target_id].client();
    assert_eq!(target_cli.counter_get(ctr, false).expect("counter_get"), 10);
    assert_eq!(
        target_cli
            .counter_add(ctr, 5, true)
            .expect("counter_add on target"),
        15
    );

    // Release or expire lock, then re-acquire on the new leader and assert t2 > t1.
    target_cli
        .lock_release(lock_obj, "holder-1", t1)
        .expect("release lock on new leader");
    let g2 = target_cli
        .lock_acquire(lock_obj, "holder-2", LockMode::Exclusive, 5_000, 0)
        .expect("acquire lock on new leader");
    let t2 = g2.fencing_token;
    assert!(
        t2 > t1,
        "fencing token must be strictly monotonic across transfer: t1={t1}, t2={t2}"
    );
}
