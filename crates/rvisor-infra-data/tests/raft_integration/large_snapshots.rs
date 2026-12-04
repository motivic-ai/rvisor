use super::*;

/// End-to-end Raft §7 chunked `InstallSnapshot` above the legacy 31.75 MiB single-frame
/// `MAX_SNAPSHOT_BYTES` ceiling: write ~33 MiB of durable Ring + Dict state while node 3 is
/// stopped, compact the leader's Raft log (proving automatic compaction succeeds above 32 MiB
/// under `DEFAULT_RAFT_MAX_SNAPSHOT_BYTES`), restart node 3, verify chunked snapshot transfer
/// and exact payload recovery after transferring leadership to node 3.
#[test]
fn raft_chunked_install_snapshot_above_32mib_recovers_lagging_follower() {
    let mut cluster = RaftDataCluster::start_3node_full(
        "chunked-snap-33mib",
        WalDurability::Fdatasync,
        500_000,
        33 * 1024 * 1024, // 33 MiB auto-compact trigger (strictly > 31.75 MiB MAX_SNAPSHOT_BYTES)
        0,                // byte-only trigger
        0, // compact all the way to applied_index so lagging node must install snapshot
        DataServiceConfig::default().raft_max_snapshot_bytes,
        |rcfg| {
            // In unoptimized debug builds (especially 4-vCPU arm64 CI), encoding/restoring +
            // fdatasync'ing a 33 MiB snapshot (including `query_state` during `sync_from_log`)
            // can take ~10s; widen Raft election/quorum/op timeouts to avoid spurious elections
            // and timeouts while synchronous encoding runs.
            rcfg.election_timeout_min_ms = 12_000;
            rcfg.election_timeout_max_ms = 15_000;
            rcfg.check_quorum_timeout_ms = 20_000;
            rcfg.default_timeout = Duration::from_secs(30);
        },
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(45), None)
        .expect("initial leader");
    let lagging_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("lagging follower");

    // Stop the lagging follower before writing >32 MiB of durable state.
    cluster.kill_node(lagging_id);

    let mut cli = cluster.replicas[&leader_id].client();
    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "chunked", "big-ring");
    ring_req.max_bytes = 64 * 1024 * 1024;
    ring_req.capacity = 10_000;
    let ring = cli.create_or_open(&ring_req).expect("create ring");
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "chunked", "kv"))
        .expect("create dict");

    // Commit the Dict entries BEFORE the Ring write loop so no in-flight proposals race
    // synchronous debug-build snapshot serialization once the final Ring batch crosses 33 MiB.
    let dict_entries: Vec<(Vec<u8>, Vec<u8>)> = (0..32u32)
        .map(|i| {
            (
                format!("chunked-key-{i:02}").into_bytes(),
                format!("chunked-val-{i:02}-payload").into_bytes(),
            )
        })
        .collect();
    cli.dict_put(dict.object_id, &dict_entries, true)
        .expect("dict_put");

    // Write 66 batches x 16 items x 32 KiB = 33 MiB inline (< 64 KiB blob spill threshold),
    // strictly exceeding legacy MAX_SNAPSHOT_BYTES (31.75 MiB). Batches 0..64 (~32.5 MiB) stay
    // strictly below the 33 MiB auto-compaction trigger; ONLY the final batch (65) crosses it,
    // so `ring_append_batch` returns cleanly before synchronous snapshot encoding begins.
    const BATCHES: usize = 66;
    const ITEMS_PER_BATCH: usize = 16;
    const ITEM_LEN: usize = 32 * 1024;
    const TOTAL_ITEMS: usize = BATCHES * ITEMS_PER_BATCH;

    let mut item_bufs: Vec<Vec<u8>> = Vec::with_capacity(ITEMS_PER_BATCH);
    for b in 0..BATCHES {
        item_bufs.clear();
        for j in 0..ITEMS_PER_BATCH {
            let seq = (b * ITEMS_PER_BATCH + j) as u64;
            let fill = ((seq % 251) as u8).wrapping_add(1);
            let mut buf = vec![fill; ITEM_LEN];
            buf[..8].copy_from_slice(&seq.to_le_bytes());
            buf[ITEM_LEN - 8..].copy_from_slice(&(!seq).to_le_bytes());
            item_bufs.push(buf);
        }
        let slices: Vec<&[u8]> = item_bufs.iter().map(Vec::as_slice).collect();
        cli.ring_append_batch(ring.object_id, &slices, true)
            .expect("ring_append_batch");
    }

    let commit_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_idx, Duration::from_secs(45));

    // Confirm leader snapshot estimate strictly exceeds legacy MAX_SNAPSHOT_BYTES (31.75 MiB).
    let leader_est = cluster.replicas[&leader_id]
        .raft
        .query_state(|sm| sm.service().estimated_snapshot_bytes())
        .expect("query_state");
    assert!(
        leader_est > rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES,
        "expected leader estimated_snapshot_bytes ({leader_est}) > MAX_SNAPSHOT_BYTES ({})",
        rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES
    );

    // Wait for automatic compaction on both live voters to succeed above 31.75 MiB so whichever
    // voter leads when the lagging follower restarts must stream the >32 MiB chunked snapshot.
    // Auto-compaction fires only once the 66th batch (>= 33 MiB) has been applied, so
    // `snapshot_index` is guaranteed to cover all 33 MiB (> MAX_SNAPSHOT_BYTES = 31.75 MiB).
    let min_oversized_snap_idx = commit_idx;
    let compact_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let all_live_compacted = cluster
            .replicas
            .iter()
            .filter(|&(&id, _)| id != lagging_id)
            .all(|(_, rep)| rep.raft.snapshot_index() >= min_oversized_snap_idx);
        if all_live_compacted {
            break;
        }
        assert!(
            Instant::now() < compact_deadline,
            "timed out waiting for >32 MiB auto-compaction on live replicas; snaps={:?} min_snap={min_oversized_snap_idx} commit={commit_idx}",
            cluster
                .replicas
                .iter()
                .filter(|&(&id, _)| id != lagging_id)
                .map(|(&id, r)| (id, r.raft.snapshot_index()))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let leader_snap_idx = cluster
        .replicas
        .iter()
        .filter(|&(&id, _)| id != lagging_id)
        .map(|(_, rep)| rep.raft.snapshot_index())
        .min()
        .expect("live replicas");
    assert!(leader_snap_idx >= min_oversized_snap_idx);

    // Restart the lagging follower: because the leader's log is compacted past the follower's
    // log, the leader must stream the >32 MiB snapshot via Raft §7 chunked InstallSnapshot.
    cluster.restart_node(lagging_id);

    let catchup_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let rep = &cluster.replicas[&lagging_id];
        if rep.raft.applied_index() >= commit_idx && rep.raft.snapshot_index() >= leader_snap_idx {
            break;
        }
        assert!(
            Instant::now() < catchup_deadline,
            "timed out waiting for lagging node {lagging_id} to install >32 MiB chunked snapshot; applied={} snap={} target_commit={commit_idx} leader_snap={leader_snap_idx}",
            rep.raft.applied_index(),
            rep.raft.snapshot_index()
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Verify stale reads on the recovered follower before leadership transfer.
    let mut lagging_cli = cluster.replicas[&lagging_id].client();
    let stale_keys: Vec<&[u8]> = dict_entries.iter().map(|(k, _)| k.as_slice()).collect();
    let stale_got = lagging_cli
        .dict_get(dict.object_id, &stale_keys, true)
        .expect("stale dict_get on recovered follower");
    assert_eq!(stale_got.len(), dict_entries.len());
    for (i, ((_, expected_val), got)) in dict_entries.iter().zip(stale_got.iter()).enumerate() {
        assert_eq!(
            got.as_ref().map(|it| it.value.as_slice()),
            Some(expected_val.as_slice()),
            "stale dict value mismatch at index {i}"
        );
    }

    // Transfer leadership to the recovered follower and verify linearizable reads across all
    // 33 MiB of Ring payloads and all Dict entries. Query the current leader dynamically in case
    // leadership rotated between the live voters during 33 MiB debug-build compaction.
    let current_leader = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("current leader before transfer");
    if current_leader != lagging_id {
        let transferred = cluster.replicas[&current_leader]
            .raft_log
            .transfer_leadership(Some(lagging_id), Duration::from_secs(30))
            .expect("transfer leadership to recovered follower");
        assert_eq!(transferred, lagging_id);
    }

    let leader_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < leader_deadline {
        if cluster.replicas[&lagging_id].raft_log.is_leader()
            && cluster.replicas[&lagging_id].raft_log.read_index().is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        cluster.replicas[&lagging_id].raft_log.is_leader(),
        "recovered node {lagging_id} should be leader after transfer"
    );

    // Linearizable Dict verification.
    let lin_got = lagging_cli
        .dict_get(dict.object_id, &stale_keys, false)
        .expect("linearizable dict_get on new leader");
    for (i, ((_, expected_val), got)) in dict_entries.iter().zip(lin_got.iter()).enumerate() {
        assert_eq!(
            got.as_ref().map(|it| it.value.as_slice()),
            Some(expected_val.as_slice()),
            "linearizable dict value mismatch at index {i}"
        );
    }

    // Linearizable Ring stats + full payload verification.
    let stats = lagging_cli
        .ring_stats(ring.object_id)
        .expect("ring_stats on new leader");
    assert_eq!(stats.len, TOTAL_ITEMS as u64);
    assert_eq!(stats.total_bytes, (TOTAL_ITEMS * ITEM_LEN) as u64);

    let mut verified = 0usize;
    let mut next_seq = 0u64;
    while verified < TOTAL_ITEMS {
        let fetched = lagging_cli
            .ring_fetch(
                ring.object_id,
                "verify-chunked-reader",
                next_seq,
                64,
                4 * 1024 * 1024,
                0,
            )
            .expect("ring_fetch on new leader");
        assert!(
            !fetched.items.is_empty(),
            "ring_fetch returned empty at verified={verified}/{TOTAL_ITEMS}"
        );
        for item in fetched.items {
            let seq = verified as u64;
            assert_eq!(item.seq, seq, "unexpected ring seq");
            assert_eq!(item.payload.len(), ITEM_LEN, "item {seq} length mismatch");
            let fill = ((seq % 251) as u8).wrapping_add(1);
            assert_eq!(&item.payload[..8], &seq.to_le_bytes());
            assert_eq!(&item.payload[ITEM_LEN - 8..], &(!seq).to_le_bytes());
            assert!(
                item.payload[8..ITEM_LEN - 8].iter().all(|&b| b == fill),
                "item {seq} interior payload corrupted"
            );
            verified += 1;
            next_seq = item.seq + 1;
        }
    }
    assert_eq!(verified, TOTAL_ITEMS);
}

/// Off-loop async Raft snapshot concurrency test (`StateMachine::begin_async_snapshot`):
/// write >32 MiB of durable Ring state while node 3 is stopped, then trigger `compact_up_to`
/// while a concurrent client thread continuously executes durable `dict_put` + linearizable
/// `dict_get(..., false)` under normal election timeouts (1.5s–2.5s).
///
/// Proves that >32 MiB snapshot encoding, CRC32C, and `raft.snap` fsync run off the Raft actor
/// loop without stalling heartbeats/proposals (zero `NotLeader`/`Timeout` errors, zero leader
/// term changes), and that restarting node 3 recovers both the >32 MiB chunked snapshot and
/// every concurrent `dict_put` committed during/after compaction.
#[test]
fn raft_off_loop_async_snapshot_above_32mib_keeps_leader_responsive_under_concurrent_writes() {
    let mut cluster = RaftDataCluster::start_3node_full(
        "async-snap-33mib-concurrent",
        WalDurability::Fdatasync,
        600_000,
        0, // disable auto-compact so we trigger compaction deterministically during concurrent load
        0,
        0,
        DataServiceConfig::default().raft_max_snapshot_bytes,
        |rcfg| {
            // Moderate election timeouts (strictly shorter than a ~10s synchronous 33 MiB debug
            // encode on 4-vCPU arm64 CI, while allowing normal disk fdatasync jitter): if >32 MiB
            // snapshot encoding ran synchronously on the Raft actor thread, heartbeats would stall
            // and trigger elections. `default_timeout` covers `compact_up_to` waiting for the
            // off-loop encode + fdatasync + rename on contended debug arm64 runners.
            rcfg.election_timeout_min_ms = 2_500;
            rcfg.election_timeout_max_ms = 4_000;
            rcfg.check_quorum_timeout_ms = 8_000;
            rcfg.default_timeout = Duration::from_secs(30);
        },
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(15), None)
        .expect("initial leader");
    let live_follower_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("live follower");
    let lagging_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id && id != live_follower_id)
        .expect("lagging follower");

    cluster.kill_node(lagging_id);

    let mut cli = cluster.replicas[&leader_id].client();
    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "async33", "big-ring");
    ring_req.max_bytes = 64 * 1024 * 1024;
    ring_req.capacity = 10_000;
    let ring = cli.create_or_open(&ring_req).expect("create ring");
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "async33", "kv"))
        .expect("create dict");

    // Populate 33 MiB of Ring state (> 31.75 MiB legacy MAX_SNAPSHOT_BYTES).
    const BATCHES: usize = 66;
    const ITEMS_PER_BATCH: usize = 16;
    const ITEM_LEN: usize = 32 * 1024;
    const TOTAL_ITEMS: usize = BATCHES * ITEMS_PER_BATCH;

    let mut item_bufs: Vec<Vec<u8>> = Vec::with_capacity(ITEMS_PER_BATCH);
    for b in 0..BATCHES {
        item_bufs.clear();
        for j in 0..ITEMS_PER_BATCH {
            let seq = (b * ITEMS_PER_BATCH + j) as u64;
            let fill = ((seq % 251) as u8).wrapping_add(1);
            let mut buf = vec![fill; ITEM_LEN];
            buf[..8].copy_from_slice(&seq.to_le_bytes());
            buf[ITEM_LEN - 8..].copy_from_slice(&(!seq).to_le_bytes());
            item_bufs.push(buf);
        }
        let slices: Vec<&[u8]> = item_bufs.iter().map(Vec::as_slice).collect();
        cli.ring_append_batch(ring.object_id, &slices, true)
            .expect("ring_append_batch");
    }

    let compact_target = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(compact_target, Duration::from_secs(30));

    let leader_est = cluster.replicas[&leader_id]
        .raft
        .query_state(|sm| sm.service().estimated_snapshot_bytes())
        .expect("query_state");
    assert!(
        leader_est > rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES,
        "expected leader estimated_snapshot_bytes ({leader_est}) > MAX_SNAPSHOT_BYTES ({})",
        rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES
    );

    let initial_term = cluster.replicas[&leader_id].raft.leader_term();

    // Spawn concurrent client thread issuing durable `dict_put` + linearizable `dict_get(..., false)`
    // continuously across the entire >32 MiB off-loop compaction window.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_flag);
    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let dict_oid = dict.object_id;
    let worker = thread::spawn(move || -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut wcli = DataClient::connect_str(&leader_addr).expect("worker connect leader");
        let mut written = Vec::new();
        let mut i = 0u64;
        while !worker_stop.load(Ordering::Relaxed) || i < 10 {
            let key = format!("conc-k-{i:06}").into_bytes();
            let val = format!("conc-v-{i:06}-during-async-snap").into_bytes();
            wcli.dict_put(dict_oid, &[(key.clone(), val.clone())], true)
                .unwrap_or_else(|e| {
                    panic!("concurrent dict_put #{i} failed during >32 MiB compaction: {e:?}")
                });
            let got = wcli
                .dict_get(dict_oid, &[key.as_slice()], false)
                .unwrap_or_else(|e| {
                    panic!(
                        "concurrent linearizable dict_get #{i} failed during >32 MiB compaction: {e:?}"
                    )
                });
            assert_eq!(
                got[0].as_ref().map(|it| it.value.as_slice()),
                Some(val.as_slice()),
                "linearizable dict_get mismatch at #{i}"
            );
            written.push((key, val));
            i += 1;
        }
        written
    });

    // Trigger >32 MiB off-loop compaction on both live voters while concurrent writes/reads run.
    let leader_raft = Arc::clone(&cluster.replicas[&leader_id].raft);
    let follower_raft = Arc::clone(&cluster.replicas[&live_follower_id].raft);
    let compact_follower = thread::spawn(move || {
        follower_raft
            .compact_up_to(compact_target)
            .expect("follower >32 MiB compact_up_to");
    });
    leader_raft
        .compact_up_to(compact_target)
        .expect("leader >32 MiB compact_up_to");
    compact_follower.join().expect("follower compact thread");

    stop_flag.store(true, Ordering::Relaxed);
    let concurrent_writes = worker.join().expect("concurrent worker thread");
    assert!(
        concurrent_writes.len() >= 10,
        "expected >= 10 concurrent dict writes during compaction, got {}",
        concurrent_writes.len()
    );

    // Verify zero leadership loss and zero leader term change throughout >32 MiB compaction.
    assert!(
        cluster.replicas[&leader_id].raft.is_leader(),
        "leader {leader_id} lost leadership during >32 MiB off-loop compaction"
    );
    assert_eq!(
        cluster.replicas[&leader_id].raft.leader_term(),
        initial_term,
        "leader term changed during >32 MiB off-loop compaction"
    );
    assert!(
        cluster.replicas[&leader_id].raft.snapshot_index() >= compact_target,
        "leader snapshot_index did not advance to {compact_target}"
    );

    // Also verify `RaftDataLog::state_snapshot()` off-loop encode path directly.
    let (snap_idx, snap_bytes) = cluster.replicas[&leader_id]
        .raft_log
        .state_snapshot()
        .expect("state_snapshot")
        .expect("snapshot present");
    assert!(snap_idx >= compact_target);
    assert!(
        snap_bytes.len() > rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES,
        "expected off-loop state_snapshot ({} bytes) > MAX_SNAPSHOT_BYTES",
        snap_bytes.len()
    );

    // Write one final post-compaction tail key, then restart lagging node 3 and verify it recovers
    // BOTH the >32 MiB chunked snapshot AND every concurrent/post-compaction Dict write.
    let tail_key = b"post-compact-tail".to_vec();
    let tail_val = b"tail-ok".to_vec();
    cli.dict_put(
        dict.object_id,
        &[(tail_key.clone(), tail_val.clone())],
        true,
    )
    .expect("post-compaction dict_put");
    let final_commit = cluster.replicas[&leader_id].raft.commit_index();

    cluster.restart_node(lagging_id);
    let catchup_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let rep = &cluster.replicas[&lagging_id];
        if rep.raft.applied_index() >= final_commit && rep.raft.snapshot_index() >= compact_target {
            break;
        }
        assert!(
            Instant::now() < catchup_deadline,
            "timed out waiting for lagging node {lagging_id} to catch up; applied={} snap={} target_commit={final_commit} compact_target={compact_target}",
            rep.raft.applied_index(),
            rep.raft.snapshot_index()
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Transfer leadership to the recovered follower and verify linearizable reads across all
    // 33 MiB of Ring data + all concurrent Dict writes + tail key.
    let transferred = cluster.replicas[&leader_id]
        .raft_log
        .transfer_leadership(Some(lagging_id), Duration::from_secs(15))
        .expect("transfer leadership to recovered follower");
    assert_eq!(transferred, lagging_id);

    let leader_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < leader_deadline {
        if cluster.replicas[&lagging_id].raft_log.is_leader()
            && cluster.replicas[&lagging_id].raft_log.read_index().is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(cluster.replicas[&lagging_id].raft_log.is_leader());

    let mut recovered_cli = cluster.replicas[&lagging_id].client();
    let stats = recovered_cli
        .ring_stats(ring.object_id)
        .expect("ring_stats on recovered leader");
    assert_eq!(stats.len, TOTAL_ITEMS as u64);
    assert_eq!(stats.total_bytes, (TOTAL_ITEMS * ITEM_LEN) as u64);

    // Spot-check first, middle, and last Ring items.
    for &seq in &[0u64, (TOTAL_ITEMS / 2) as u64, (TOTAL_ITEMS - 1) as u64] {
        let fetched = recovered_cli
            .ring_fetch(ring.object_id, "verify-async", seq, 1, 64 * 1024, 0)
            .expect("ring_fetch spot check");
        assert_eq!(fetched.items.len(), 1);
        let item = &fetched.items[0];
        assert_eq!(item.seq, seq);
        assert_eq!(item.payload.len(), ITEM_LEN);
        assert_eq!(&item.payload[..8], &seq.to_le_bytes());
        assert_eq!(&item.payload[ITEM_LEN - 8..], &(!seq).to_le_bytes());
    }

    // Verify EVERY concurrent dict_put + post-compaction tail key on the recovered leader.
    for chunk in concurrent_writes.chunks(64) {
        let keys: Vec<&[u8]> = chunk.iter().map(|(k, _)| k.as_slice()).collect();
        let got = recovered_cli
            .dict_get(dict.object_id, &keys, false)
            .expect("linearizable dict_get on recovered leader");
        for ((k, expected_v), got_item) in chunk.iter().zip(got.iter()) {
            assert_eq!(
                got_item.as_ref().map(|it| it.value.as_slice()),
                Some(expected_v.as_slice()),
                "missing or mismatched concurrent key {:?}",
                String::from_utf8_lossy(k)
            );
        }
    }
    let tail_got = recovered_cli
        .dict_get(dict.object_id, &[tail_key.as_slice()], false)
        .expect("tail dict_get");
    assert_eq!(
        tail_got[0].as_ref().map(|it| it.value.as_slice()),
        Some(tail_val.as_slice())
    );
}
