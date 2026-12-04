use crate::FLAG_STALE_OK;

use super::*;

#[test]
fn serving_snapshots_refuse_the_failed_index() {
    let (node, svc) = serving_ring();
    let term = node.leader_term();
    let replacement = svc.encode_snapshot(node.applied_index() + 2, term).unwrap();
    let bad = propose_bad(&node, vec![255]);
    let capture = svc
        .capture_frozen_snapshot(node.applied_index(), term)
        .map(drop);
    let encode = svc.encode_snapshot(node.applied_index(), term).map(drop);
    let restore = svc.restore_snapshot(&replacement);
    assert!(
        capture.is_err() && encode.is_err() && restore.is_err(),
        "capture {capture:?}, encode {encode:?}, restore {restore:?}"
    );
    for err in [
        capture.unwrap_err(),
        encode.unwrap_err(),
        restore.unwrap_err(),
    ] {
        check_reason(&err.to_string(), bad, "unknown WAL command");
    }
}

#[test]
fn parked_dispatch_refuses_a_stop_after_admission() {
    let (node, svc) = serving_ring();
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_str("");
    w.write_u64(0);
    w.write_u32(1);
    w.write_u32(0);
    w.write_u32(2000);
    let bad = std::thread::scope(|scope| {
        let svc_ref = &svc;
        let waiter = scope.spawn(move || {
            let mut out = BinWriter::new();
            let (result, _) =
                svc_ref.dispatch_frame(Opcode::RingFetch, 0, 41, w.into_vec(), &mut out);
            (result, out.into_vec())
        });
        wait_for(|| (svc.inflight_streams_with_id(41) == 1).then_some(()));
        let bad = match node.propose(vec![255]) {
            Ok(receipt) => receipt.index,
            Err(RaftError::StateMachineStopped(idx)) => idx,
            Err(other) => panic!("unexpected propose error: {other:?}"),
        };
        let (result, body) = waiter.join().unwrap();
        check_reason(&result.unwrap_err().to_string(), bad, "unknown WAL command");
        assert!(body.is_empty());
        bad
    });
    assert_eq!(node.stopped_at(), Some(bad));
}

#[test]
fn dispatch_keeps_a_stopped_proposal_ambiguous() {
    let node = nodes(1, &counter_command(12, 7)).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_counter(None, None, Consistency::Global))
        .unwrap();
    let svc = service(Arc::new(RaftDataLog::from_node(node.clone())));
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_i64(7);
    let mut out = BinWriter::new();
    let err = svc
        .dispatch_frame(Opcode::CounterAdd, 0, 1, w.into_vec(), &mut out)
        .0
        .unwrap_err();
    assert!(err.outcome_unknown(), "{err}");
    check_reason(&err.to_string(), node.last_index(), "truncated");
}

#[test]
fn parked_subscription_reports_ambiguous_commit_after_stop() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Future, 1)).unwrap();
    let svc = Arc::new(service(Arc::new(RaftDataLog::from_node(node.clone()))));
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_u128(0);
    w.write_str("subscriber");
    w.write_u32(2000);
    std::thread::scope(|scope| {
        let svc_ref = &svc;
        let waiter = scope.spawn(move || {
            svc_ref
                .dispatch_frame(
                    Opcode::FutureSubscribe,
                    0,
                    42,
                    w.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        });
        wait_for(|| (svc.inflight_streams_with_id(42) == 1).then_some(()));
        let bad = match node.propose(vec![255]) {
            Ok(receipt) => receipt.index,
            Err(RaftError::StateMachineStopped(idx)) => idx,
            Err(other) => panic!("unexpected propose error: {other:?}"),
        };
        let err = waiter.join().unwrap().unwrap_err();
        assert!(err.outcome_unknown(), "{err}");
        check_reason(&err.to_string(), bad, "unknown WAL command");
    });
}

#[test]
fn cancelled_parked_subscription_reports_ambiguous_after_stop() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Future, 1)).unwrap();
    let svc = Arc::new(service(Arc::new(RaftDataLog::from_node(node.clone()))));
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_u128(0);
    w.write_str("subscriber");
    w.write_u32(10_000);
    std::thread::scope(|scope| {
        let svc_ref = &svc;
        let waiter = scope.spawn(move || {
            svc_ref
                .dispatch_frame(
                    Opcode::FutureSubscribe,
                    0,
                    43,
                    w.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        });
        wait_for(|| (svc.inflight_streams_with_id(43) == 1).then_some(()));
        let bad = propose_bad(&node, vec![255]);
        wait_for(|| (node.stopped_at() == Some(bad)).then_some(()));
        assert!(svc.cancel_stream(43));
        let err = waiter.join().unwrap().unwrap_err();
        assert!(err.outcome_unknown(), "{err:?}");
        check_reason(&err.to_string(), bad, "unknown WAL command");
    });
}

#[test]
fn sync_counter_delta_reports_ambiguous_after_stop() {
    // Truncating WAL_CMD_COUNTER_MERGE_DELTA (tag 13) on the applying voter must return an
    // unknown outcome (Timeout) rather than definite Draining.
    let mut merge_wal = BinWriter::new();
    merge_wal.write_u8(13);
    merge_wal.write_u64(1);
    merge_wal.write_u32(1);
    merge_wal.write_u32(2);
    merge_wal.write_u64(9);
    merge_wal.write_u64(0);
    let node = nodes(1, merge_wal.as_slice()).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_counter(None, None, Consistency::Regional))
        .unwrap();
    let svc = service(Arc::new(RaftDataLog::from_node(node.clone())));

    let mut req = BinWriter::new();
    req.write_str("ns");
    req.write_str("counter");
    req.write_u32(2);
    req.write_u32(1);
    req.write_u32(2);
    req.write_u64(9);
    req.write_u64(0);
    let mut out = BinWriter::new();
    let err = svc
        .dispatch_frame(Opcode::SyncCounterDelta, 0, 1, req.into_vec(), &mut out)
        .0
        .unwrap_err();
    assert!(err.outcome_unknown(), "{err:?}");
    assert!(out.as_slice().is_empty());
    check_reason(
        &err.to_string(),
        node.last_index(),
        "requires at least 20 bytes",
    );
}

#[test]
fn forwarded_counter_add_reports_ambiguous_after_stop() {
    use crate::error::StatusCode;
    use crate::proto::{CreateOrOpenResp, FrameHeader, read_raw_frame, write_frame};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicI64;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home_addr = listener.local_addr().unwrap().to_string();
    let home_value = AtomicI64::new(0);

    let west_node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (west_node.is_leader() && west_node.read_index().is_ok()).then_some(()));

    let mut cfg = DataServiceConfig {
        region_name: "west".into(),
        region_id: 2,
        ..DataServiceConfig::default()
    };
    cfg.remote_regions.insert("east".into(), home_addr);
    let west_svc = DataService::with_raft_log(
        cfg,
        Arc::new(RaftDataLog::from_node(west_node.clone())),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();

    std::thread::scope(|scope| {
        let west_node_ref = &west_node;
        let home_value_ref = &home_value;
        let server = scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut buf = Vec::new();
            while let Some(raw) = read_raw_frame(&mut stream, &mut buf).unwrap() {
                let opcode = Opcode::from_u16(raw.opcode).unwrap();
                let mut reply = BinWriter::new();
                match opcode {
                    Opcode::CreateOrOpenObject => {
                        let resp = CreateOrOpenResp {
                            object_id: 77,
                            kind: ObjectKind::Counter,
                            consistency: Consistency::Global,
                            created: true,
                            read_token: 0,
                            write_token: 0,
                        };
                        resp.encode(&mut reply);
                    }
                    Opcode::CounterAdd => {
                        let mut r = crate::BinReader::new(&buf);
                        let _oid = r.read_u64().unwrap();
                        let delta = r.read_i64().unwrap();
                        let new_val = home_value_ref.fetch_add(delta, Ordering::SeqCst) + delta;
                        // Stop the forwarding member AFTER home has applied the mutation,
                        // before sending back the Ok reply.
                        let bad = propose_bad(west_node_ref, vec![255]);
                        wait_for(|| (west_node_ref.stopped_at() == Some(bad)).then_some(()));
                        reply.write_i64(new_val);
                    }
                    other => panic!("unexpected forwarded opcode: {other:?}"),
                }
                let hdr = FrameHeader::response(opcode, StatusCode::Ok, raw.stream_id, 0);
                write_frame(&mut stream, &hdr, reply.as_slice()).unwrap();
                if opcode == Opcode::CounterAdd {
                    break;
                }
            }
        });

        let mut create_req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "global-c");
        create_req.consistency = Consistency::Global;
        create_req.home_region = "east".into();
        let mut cw = BinWriter::new();
        create_req.encode(&mut cw);
        let mut out = BinWriter::new();
        west_svc
            .dispatch_frame(Opcode::CreateOrOpenObject, 0, 1, cw.into_vec(), &mut out)
            .0
            .unwrap();
        let mut rr = crate::BinReader::new(out.as_slice());
        let created = CreateOrOpenResp::decode(&mut rr).unwrap();

        let mut add_w = BinWriter::new();
        add_w.write_u64(created.object_id);
        add_w.write_i64(7);
        out.clear();
        let err = west_svc
            .dispatch_frame(Opcode::CounterAdd, 0, 2, add_w.into_vec(), &mut out)
            .0
            .unwrap_err();
        server.join().unwrap();

        assert_eq!(home_value.load(Ordering::SeqCst), 7);
        assert!(
            err.outcome_unknown(),
            "applied forwarded write must not return definite error: {err:?}"
        );
        assert!(out.as_slice().is_empty());
    });
}

#[test]
fn leased_queue_get_returns_draining_and_gives_back_item_after_stop() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Queue, 1)).unwrap();
    let blobs = Arc::new(HookBlobStore::new());
    let cfg = DataServiceConfig {
        blob_spill_threshold: 0,
        ..DataServiceConfig::default()
    };
    let svc = DataService::with_raft_log(
        cfg,
        Arc::new(RaftDataLog::from_node(node.clone())),
        blobs.clone(),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();

    let mut put = BinWriter::new();
    put.write_u64(1);
    put.write_u64(0);
    put.write_u32(1);
    put.write_bytes(b"payload");
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::QueuePut,
        crate::FLAG_DURABLE,
        1,
        put.into_vec(),
        &mut out,
    )
    .0
    .unwrap();

    let node_stop = node.clone();
    blobs.arm_on_get(move || {
        let bad = propose_bad(&node_stop, vec![255]);
        wait_for(|| (node_stop.stopped_at() == Some(bad)).then_some(()));
    });

    // Non-auto-ack QueueGet leases the item, reads its spilled payload (triggering stop), and
    // must give the item back and return definite Draining rather than Timeout.
    let mut get = BinWriter::new();
    get.write_u64(1);
    get.write_str("consumer-a");
    get.write_u32(1);
    get.write_u32(0);
    get.write_u64(30_000);
    get.write_u8(0);
    out.clear();
    let err = svc
        .dispatch_frame(Opcode::QueueGet, 0, 2, get.into_vec(), &mut out)
        .0
        .unwrap_err();
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining for refused leased delivery, got {err:?}"
    );
    assert!(out.as_slice().is_empty());
    // Verify the item was returned to ready (not left hidden in in_flight).
    let (ready, in_flight) = svc.queue_counts_for_test(1);
    assert_eq!((ready, in_flight), (1, 0));
}

#[test]
fn direct_ready_ring_fetch_refuses_stop_during_blob_read() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Ring, 1)).unwrap();
    let blobs = Arc::new(HookBlobStore::new());
    let cfg = DataServiceConfig {
        blob_spill_threshold: 0,
        ..DataServiceConfig::default()
    };
    let svc = DataService::with_raft_log(
        cfg,
        Arc::new(RaftDataLog::from_node(node.clone())),
        blobs.clone(),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();

    let mut append = BinWriter::new();
    append.write_u64(1);
    append.write_u32(1);
    append.write_bytes(b"prefix");
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::RingAppend,
        crate::FLAG_DURABLE,
        1,
        append.into_vec(),
        &mut out,
    )
    .0
    .unwrap();

    let node_stop = node.clone();
    blobs.arm_on_get(move || {
        let bad = propose_bad(&node_stop, vec![255]);
        wait_for(|| (node_stop.stopped_at() == Some(bad)).then_some(()));
    });

    let mut fetch = BinWriter::new();
    fetch.write_u64(1);
    fetch.write_str("");
    fetch.write_u64(0);
    fetch.write_u32(1);
    fetch.write_u32(0);
    fetch.write_u32(0);
    out.clear();
    let res = svc
        .try_ring_fetch_or_park(
            crate::auth::Caller::None,
            FLAG_STALE_OK,
            fetch.as_slice(),
            &mut out,
            |_, _, _, _, _, _, _| -> Result<_, ()> { unreachable!("ready fetch must not park") },
        )
        .unwrap();
    let Err(err) = res else {
        panic!("expected Draining when member stops during direct ready blob read");
    };
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining when member stops during direct ready blob read, got {err:?}"
    );
    assert!(out.as_slice().is_empty());
    check_reason(
        &err.to_string(),
        node.stopped_at().unwrap(),
        "unknown WAL command",
    );
}

#[test]
fn serving_restore_refuses_stop_during_decode() {
    // Build a valid replacement snapshot containing a Queue (whose decode calls clock.now_unix_ms())
    // and Counter value 99 at a higher index.
    let donor = DataService::in_memory();
    let mut cw = BinWriter::new();
    CreateOrOpenReq::named(ObjectKind::Counter, "ns", "counter").encode(&mut cw);
    donor
        .dispatch_frame(
            Opcode::CreateOrOpenObject,
            0,
            1,
            cw.into_vec(),
            &mut BinWriter::new(),
        )
        .0
        .unwrap();
    let mut qw = BinWriter::new();
    CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q").encode(&mut qw);
    donor
        .dispatch_frame(
            Opcode::CreateOrOpenObject,
            0,
            2,
            qw.into_vec(),
            &mut BinWriter::new(),
        )
        .0
        .unwrap();
    let mut add = BinWriter::new();
    add.write_u64(1);
    add.write_i64(99);
    donor
        .dispatch_frame(
            Opcode::CounterAdd,
            crate::FLAG_DURABLE,
            3,
            add.into_vec(),
            &mut BinWriter::new(),
        )
        .0
        .unwrap();
    let replacement = donor.encode_snapshot(10, LeaderTerm(1)).unwrap();

    // Target serving service on a 1-voter Raft node with counter value 1 and a HookClock.
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_counter(None, None, Consistency::Global))
        .unwrap();
    node.propose(counter_command(12, 1)).unwrap();
    let clock = Arc::new(HookClock::new());
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(RaftDataLog::from_node(node.clone())),
        Arc::new(MemoryStore::new()),
        clock.clone(),
    )
    .unwrap();

    let node_stop = node.clone();
    clock.arm_on_now(move || {
        let bad = propose_bad(&node_stop, vec![255]);
        wait_for(|| (node_stop.stopped_at() == Some(bad)).then_some(()));
    });

    let err = svc.restore_snapshot(&replacement).unwrap_err();
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining when member stops during restore decode, got {err:?}"
    );
    check_reason(
        &err.to_string(),
        node.stopped_at().unwrap(),
        "unknown WAL command",
    );
    // Catalog must remain untouched (counter still 1, not replaced by 99).
    let raw_snap = svc
        .capture_snapshot_state(node.applied_index(), node.leader_term())
        .unwrap()
        .encode()
        .unwrap();
    let check_svc = DataService::in_memory();
    check_svc.restore_snapshot(&raw_snap).unwrap();
    assert_eq!(counter(&check_svc, 0).unwrap(), 1);
}

#[test]
fn broken_blob_store_stops_raft_state_machine_on_malformed_spilling_record() {
    // 1. Direct state-machine apply: malformed spilling records stop at that index
    //    instead of returning a blob storage error and advancing last_applied_index.
    let mut bad_ring = BinWriter::new();
    bad_ring.write_u8(3); // WAL_CMD_RING_APPEND
    bad_ring.write_u64(1);
    bad_ring.write_u32(1);
    bad_ring.write_u8(0);
    bad_ring.write_bytes(b"would-spill");
    bad_ring.write_u8(0xAA); // trailing garbage byte

    let mut bad_tx = BinWriter::new();
    bad_tx.write_u8(10); // WAL_CMD_DICT_TX
    bad_tx.write_u64(1);
    bad_tx.write_u64(100);
    bad_tx.write_u32(2);
    bad_tx.write_u8(1); // Put
    bad_tx.write_bytes(b"k1");
    bad_tx.write_u8(0);
    bad_tx.write_bytes(b"would-spill");
    bad_tx.write_u8(99); // invalid op
    bad_tx.write_bytes(b"k2");

    for (kind, bad, reason) in [
        (ObjectKind::Ring, bad_ring.into_vec(), "trailing bytes"),
        (
            ObjectKind::Dict,
            bad_tx.into_vec(),
            "invalid WAL_CMD_DICT_TX op 99",
        ),
    ] {
        let mut sm =
            DataRaftStateMachine::with_blob_store_for_test(Arc::new(FailingPutBlobStore), 0);
        let create = create_kind(kind, 1);
        assert!(sm.apply(1, LeaderTerm(1), &create).is_empty());
        let resp = sm.apply(2, LeaderTerm(1), &bad);
        assert_eq!(sm.stopped_at(), Some(2));
        assert_eq!(sm.last_applied_index(), 1);
        assert_eq!(resp.first(), Some(&1));
        check_reason(std::str::from_utf8(&resp[1..]).unwrap(), 2, reason);
    }

    // 2. Valid spilling record with broken blob store returns a storage error without stopping.
    let mut valid_ring = BinWriter::new();
    valid_ring.write_u8(3); // WAL_CMD_RING_APPEND
    valid_ring.write_u64(1);
    valid_ring.write_u32(1);
    valid_ring.write_u8(0);
    valid_ring.write_bytes(b"would-spill");
    let mut sm = DataRaftStateMachine::with_blob_store_for_test(Arc::new(FailingPutBlobStore), 0);
    assert!(
        sm.apply(1, LeaderTerm(1), &create_kind(ObjectKind::Ring, 1))
            .is_empty()
    );
    let resp = sm.apply(2, LeaderTerm(1), valid_ring.as_slice());
    assert_eq!(sm.stopped_at(), None);
    assert_eq!(sm.last_applied_index(), 2);
    assert_eq!(resp.first(), Some(&1));
    let msg = std::str::from_utf8(&resp[1..]).unwrap();
    assert!(msg.contains("blob store error"), "{msg}");

    // 3. Full 1-node RaftNode with broken blob store stops at the malformed spilling record's index.
    let bound = BoundRaftNode::bind_ephemeral().unwrap();
    let voters = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let mut cfg = RaftConfig::new(1, voters, WalDurability::InMemory, None);
    cfg.heartbeat_interval_ms = 25;
    cfg.election_timeout_min_ms = 120;
    cfg.election_timeout_max_ms = 220;
    let node = Arc::new(
        RaftNode::spawn(
            cfg,
            DataRaftStateMachine::with_blob_store_for_test(Arc::new(FailingPutBlobStore), 0),
            Some(bound),
        )
        .unwrap(),
    );
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Ring, 1)).unwrap();

    let mut bad_ring_raft = BinWriter::new();
    bad_ring_raft.write_u8(3);
    bad_ring_raft.write_u64(1);
    bad_ring_raft.write_u32(1);
    bad_ring_raft.write_u8(0);
    bad_ring_raft.write_bytes(b"would-spill");
    bad_ring_raft.write_u8(0xAA);
    let bad_index = propose_bad(&node, bad_ring_raft.into_vec());
    wait_for(|| (node.stopped_at() == Some(bad_index)).then_some(()));
    node.shutdown();
}
