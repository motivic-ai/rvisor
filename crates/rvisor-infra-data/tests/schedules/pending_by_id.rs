//! Schedules for #2261 item 4: pending (`creation_pending`) objects must not be reachable
//! by number or burst dispatch or cross-region delta export, and `DeleteObject` on a
//! replicated entry whose `CREATE` timed out must log `WAL_CMD_DELETE_OBJECT`.

use super::*;

fn encode_dict_put(object_id: u64, key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    w.write_bytes(val);
    w.into_vec()
}

#[test]
fn pending_named_dict_is_not_reachable_by_id_or_burst() {
    let dir = super::super::tests::fresh_dir("pending-by-id");
    let log = Arc::new(LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalBuffered).unwrap());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (server, mut client) = serve_without_reaper(svc);

    let seed = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "seed"))
        .unwrap()
        .object_id;
    assert_eq!(seed, 1);

    let pending_req = CreateOrOpenReq::named(ObjectKind::Dict, "ns", "pending");
    let (hook, inserted, release) = super::super::parked_export::pause();
    let svc_ref = server.service();

    let publisher_res = std::thread::scope(|scope| {
        let publisher = scope.spawn(move || {
            AFTER_CATALOG_INSERT.set(Some(hook));
            let mut body = BinWriter::new();
            pending_req.encode(&mut body);
            let mut out = BinWriter::new();
            svc_ref
                .dispatch_frame(Opcode::CreateOrOpenObject, 0, 1, body.into_vec(), &mut out)
                .0?;
            CreateOrOpenResp::decode(&mut BinReader::new(out.as_slice()))
        });

        inserted
            .recv_timeout(Duration::from_secs(8))
            .expect("publisher should pause after catalog insert");

        let guessed_id = seed + 1;
        assert!(
            matches!(
                client.dict_len(guessed_id, false),
                Err(DataError::NotFound(_))
            ),
            "guessed-id DictLen on pending object must return NotFound"
        );
        assert!(
            matches!(
                client.dict_put(guessed_id, &[(b"k", b"v")], false),
                Err(DataError::NotFound(_))
            ),
            "guessed-id DictPut on pending object must return NotFound"
        );

        let payload = encode_dict_put(guessed_id, b"bk", b"bv");
        let mut frames = vec![BufferedBurstFrame {
            hdr: FrameHeader::request(Opcode::DictPut, FLAG_DURABLE, 1, payload.len() as u32),
            payload,
        }];
        let mut results = Vec::new();
        svc_ref.dispatch_durable_burst(1, Caller::None, &mut frames, &mut results);
        assert_eq!(results.len(), 1);
        assert!(
            matches!(results[0].1, Err(DataError::NotFound(_))),
            "burst DictPut on pending object must return NotFound, got {:?}",
            results[0].1
        );

        log.fail_buffered_write_after(0, false);
        release.send(()).unwrap();
        publisher.join().unwrap()
    });

    assert!(
        publisher_res.is_err(),
        "publisher CREATE must fail after WAL write failure: {publisher_res:?}"
    );
    drop((client, server, log));

    // Reopen from WAL: id=2 was never logged, so a replacement takes id=2 with len 0.
    let log2 = Arc::new(LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalBuffered).unwrap());
    let svc2 = DataService::open(
        DataServiceConfig::default(),
        log2,
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (_server2, mut client2) = serve_without_reaper(svc2);
    let replacement = client2
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns",
            "replacement",
        ))
        .unwrap();
    assert_eq!(replacement.object_id, 2);
    assert_eq!(client2.dict_len(replacement.object_id, false).unwrap(), 0);
}

#[test]
fn pending_local_regional_dict_emits_no_cross_region_delta() {
    let peer_cfg = DataServiceConfig {
        region_name: "away".into(),
        region_id: 2,
        ..Default::default()
    };
    let peer_svc = DataService::open(
        peer_cfg,
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (peer_server, mut peer_client) = serve_without_reaper(peer_svc);

    let dir = super::super::tests::fresh_dir("pending-local-delta");
    let log = Arc::new(LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalBuffered).unwrap());
    let mut src_cfg = DataServiceConfig::default();
    src_cfg
        .remote_regions
        .insert("away".into(), peer_server.bound_addr().to_string());
    let src_svc = DataService::open(
        src_cfg,
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (src_server, mut src_client) = serve_without_reaper(src_svc);

    let seed = src_client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "sync", "seed"))
        .unwrap()
        .object_id;
    assert_eq!(seed, 1);

    let pending_req = CreateOrOpenReq::named(ObjectKind::Dict, "sync", "pending");
    let (hook, inserted, release) = super::super::parked_export::pause();
    let svc_ref = src_server.service();

    let publisher_res = std::thread::scope(|scope| {
        let publisher = scope.spawn(move || {
            AFTER_CATALOG_INSERT.set(Some(hook));
            let mut body = BinWriter::new();
            pending_req.encode(&mut body);
            let mut out = BinWriter::new();
            svc_ref
                .dispatch_frame(Opcode::CreateOrOpenObject, 0, 1, body.into_vec(), &mut out)
                .0?;
            CreateOrOpenResp::decode(&mut BinReader::new(out.as_slice()))
        });

        inserted
            .recv_timeout(Duration::from_secs(8))
            .expect("publisher should pause after catalog insert");

        let guessed_id = seed + 1;
        assert!(
            matches!(
                src_client.dict_put(guessed_id, &[(b"k", b"v")], false),
                Err(DataError::NotFound(_))
            ),
            "guessed-id DictPut on pending regional dict must return NotFound"
        );
        assert_eq!(
            svc_ref.sync_cross_region_once(),
            0,
            "sync_cross_region_once must not export deltas for pending object"
        );
        assert!(
            matches!(
                peer_client.open_object("sync", "pending", Some(ObjectKind::Dict)),
                Err(DataError::NotFound(_))
            ),
            "remote peer must not receive pending object"
        );

        log.fail_buffered_write_after(0, false);
        release.send(()).unwrap();
        publisher.join().unwrap()
    });

    assert!(
        publisher_res.is_err(),
        "publisher CREATE must fail after WAL write failure: {publisher_res:?}"
    );
    assert_eq!(src_server.service().sync_cross_region_once(), 0);
    assert!(matches!(
        peer_client.open_object("sync", "pending", Some(ObjectKind::Dict)),
        Err(DataError::NotFound(_))
    ));
}

#[test]
fn replicated_delete_after_timed_out_create_logs_delete_and_does_not_resurrect() {
    let dir = super::super::tests::fresh_dir("ctrl1-delete-after-timeout");
    let (nodes, leader_idx) = three_voters_in(Some(&dir.0));
    let (nodes, leader, service) = publisher_on((nodes, leader_idx));
    let (server, mut client) = serve_without_reaper(service);

    let follower_node = nodes
        .iter()
        .find(|n| n.node_id() != leader.node_id())
        .unwrap()
        .clone();
    let follower_svc = DataService::from_raft_node(
        DataServiceConfig::default(),
        follower_node,
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (_follower_server, mut observer) = serve_without_reaper(follower_svc);

    let req = CreateOrOpenReq::named(ObjectKind::Dict, "ctrl1", "obj");
    let (hook, at_rollback, release) = super::super::parked_export::pause();
    let svc_ref = server.service();

    partition_followers(&nodes, &leader, true);

    let publisher_res = std::thread::scope(|scope| {
        let publisher = scope.spawn(move || {
            BEFORE_CREATE_ROLLBACK.set(Some(hook));
            let mut body = BinWriter::new();
            req.encode(&mut body);
            let mut out = BinWriter::new();
            svc_ref
                .dispatch_frame(Opcode::CreateOrOpenObject, 0, 1, body.into_vec(), &mut out)
                .0?;
            CreateOrOpenResp::decode(&mut BinReader::new(out.as_slice()))
        });

        at_rollback
            .recv_timeout(Duration::from_secs(8))
            .expect("publisher should time out and pause before rollback");

        // Heal quorum: the timed-out CREATE commits at index 2 on all three voters.
        partition_followers(&nodes, &leader, false);
        assert!(
            wait_for(|| nodes.iter().all(|n| n.applied_index() >= 2)),
            "all voters should apply timed-out CREATE at index 2"
        );

        let follower_open = observer
            .open_object_with_flags("ctrl1", "obj", Some(ObjectKind::Dict), FLAG_STALE_OK)
            .expect("follower should see committed CREATE");
        assert_eq!(follower_open.object_id, 1);

        let before_delete = leader.last_index();
        assert_eq!(before_delete, 2);

        let deleted = client
            .delete_object(follower_open.object_id)
            .expect("DeleteObject on leader must succeed");
        assert!(deleted, "DeleteObject must answer deleted=true");

        let after_delete = leader.last_index();
        assert_eq!(
            after_delete,
            before_delete + 1,
            "DeleteObject must append WAL_CMD_DELETE_OBJECT (committed index 2 -> 3)"
        );

        release.send(()).unwrap();
        publisher.join().unwrap()
    });

    assert!(
        matches!(publisher_res, Err(DataError::Timeout(_))),
        "publisher must still report Timeout, got {publisher_res:?}"
    );

    assert!(
        wait_for(|| nodes.iter().all(|n| n.applied_index() >= 3)),
        "all voters should apply DELETE at index 3"
    );

    // Object must be gone on leader, on follower, and after recovering a fresh service from the log.
    assert!(matches!(
        client.open_object("ctrl1", "obj", Some(ObjectKind::Dict)),
        Err(DataError::NotFound(_))
    ));
    assert!(matches!(
        observer.open_object_with_flags("ctrl1", "obj", Some(ObjectKind::Dict), FLAG_STALE_OK),
        Err(DataError::NotFound(_))
    ));

    let recovered = DataService::from_raft_node(
        DataServiceConfig::default(),
        leader.clone(),
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (_rec_server, mut rec_client) = serve_without_reaper(recovered);
    assert!(
        matches!(
            rec_client.open_object("ctrl1", "obj", Some(ObjectKind::Dict)),
            Err(DataError::NotFound(_))
        ),
        "deleted object must NOT resurrect after recovery"
    );

    for node in nodes {
        node.shutdown();
    }
}

#[test]
fn local_wal_delete_after_failed_lazy_create_returns_true_without_delete_record() {
    let dir = super::super::tests::fresh_dir("local-lazy-create-delete");
    let log = Arc::new(
        LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (_server, mut client) = serve_without_reaper(svc);

    let id = client
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "lazy", 0))
        .unwrap()
        .object_id;
    assert_eq!(client.counter_add(id, 5, false).unwrap(), 5);
    assert_eq!(log.last_index(), 0);

    log.fail_next_syncs(2);
    let set = client.counter_set(id, 42, true);
    assert!(matches!(set, Err(DataError::Timeout(_))), "{set:?}");
    let index_after_failed_create = log.last_index();
    assert_eq!(index_after_failed_create, 1);

    // Local WAL: DeleteObject must return true WITHOUT logging WAL_CMD_DELETE_OBJECT.
    assert!(client.delete_object(id).unwrap());
    assert_eq!(log.last_index(), index_after_failed_create);
    assert!(matches!(
        client.counter_get(id, false),
        Err(DataError::NotFound(_))
    ));
}
