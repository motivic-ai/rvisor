use super::*;
use rvisor_infra_data::BinWriter;
use rvisor_infra_log::raft::NoopStateMachine;

fn fenced_open() -> Vec<u8> {
    let mut wal = BinWriter::new();
    wal.write_u8(24);
    for x in [1, 60_000, 2_060_000] {
        wal.write_u64(x);
    }
    wal.write_u16(2);
    wal.write_u64(9);
    wal.write_u64(99);
    // This layout omits the final now_ms field required by this decoder.
    wal.into_vec()
}

fn check_open(log: Arc<dyn DataLog>, index: u64) {
    let reopened = DataService::open(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(2_000_000)),
    );
    match reopened {
        Ok(svc) => panic!(
            "opened at {index} with fence {:?}",
            svc.highest_fence(JobId::new(2, 9))
        ),
        Err(err) => {
            let message = err.to_string();
            assert!(
                message.contains(&format!("index {index}")) && message.contains("truncated"),
                "{message}"
            );
        }
    }
}

#[test]
fn review_raft_reopen_rejects_old_fenced_open_record() {
    let cluster = RaftCluster::start_3node("review-old-wal", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let local = &cluster.replicas[&leader];
    let index = match local.raft.propose(fenced_open()) {
        Ok(r) => r.index,
        Err(rvisor_infra_log::raft::RaftError::StateMachineStopped(idx)) => idx,
        Err(err) => panic!("unexpected propose error: {err:?}"),
    };
    check_open(local.raft_log.clone(), index);
}

#[test]
fn review_cold_recovery_from_a_legacy_fenced_open_in_the_raft_wal() {
    let dir = TempDirGuard::new("review-legacy-fenced-open");
    let writer_bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
    let config = |addr| {
        let voters = ClusterConfig::voters_only(vec![(1, addr)]);
        let mut cfg = RaftConfig::new(
            1,
            voters,
            WalDurability::Fdatasync,
            Some(dir.path().join("voter")),
        );
        cfg.heartbeat_interval_ms = 25;
        cfg.election_timeout_min_ms = 150;
        cfg.election_timeout_max_ms = 300;
        cfg
    };
    let writer = RaftNode::spawn(
        config(writer_bound.addr),
        NoopStateMachine,
        Some(writer_bound),
    )
    .unwrap();
    wait_until(Duration::from_secs(8), "elect writer", || {
        writer.is_leader() && writer.read_index().is_ok()
    });
    let index = writer.propose(fenced_open()).unwrap().index;
    assert_eq!(writer.snapshot_index(), 0);
    writer.shutdown();
    for _ in 0..2 {
        let bound = BoundRaftNode::bind_ephemeral().unwrap();
        let node = Arc::new(
            RaftNode::spawn(
                config(bound.addr),
                DataRaftStateMachine::default(),
                Some(bound),
            )
            .unwrap(),
        );
        wait_until(
            Duration::from_secs(8),
            "restarted voter stops at bad record",
            || node.stopped_at() == Some(index),
        );
        check_open(Arc::new(RaftDataLog::from_node(node.clone())), index);
        assert_eq!(node.snapshot_index(), 0);
        node.shutdown();
    }
}

#[test]
fn local_wal_open_reports_bad_index() {
    let dir = TempDirGuard::new("bad-local-record");
    let open =
        || LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    let wal = open();
    let index = wal.append(&fenced_open()).unwrap();
    wal.flush().unwrap();
    drop(wal);
    check_open(Arc::new(open()), index);
}

fn append_create(wal: &LocalWalDataLog, id: u64, kind: ObjectKind) {
    let mut w = BinWriter::new();
    w.write_u8(1);
    w.write_u64(id);
    let mut req = CreateOrOpenReq::named(kind, "ns", format!("object-{id}"));
    req.consistency = Consistency::Regional;
    req.durable_default = true;
    req.encode(&mut w);
    w.write_u128(0);
    w.write_u128(0);
    wal.append(w.as_slice()).unwrap();
}

fn replay_with_store_failure(
    kind: ObjectKind,
    prepare: impl FnOnce(&LocalWalDataLog, &mut BinWriter),
) -> (TempDirGuard, DataService) {
    let dir = TempDirGuard::new("wal-blob-error");
    let root = dir.path().join("blobs");
    let store = rvisor_blob::LocalDirStore::open(&root).unwrap();
    let wal = Arc::new(LocalWalDataLog::in_memory());
    let svc = DataService::open(
        DataServiceConfig {
            blob_spill_threshold: 0,
            ..Default::default()
        },
        wal.clone(),
        Arc::new(store),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    append_create(&wal, 1, kind);
    svc.sync_from_log().unwrap();
    let mut record = BinWriter::new();
    prepare(&wal, &mut record);
    let index = wal.append(record.as_slice()).unwrap();
    let backup = dir.path().join("backup");
    fs::rename(&root, &backup).unwrap();
    fs::write(&root, []).unwrap();
    let err = svc.sync_from_log().unwrap_err();
    assert!(
        matches!(err, DataError::InternalError(ref m) if m.contains("blob store error")),
        "{err}"
    );
    fs::remove_file(&root).unwrap();
    fs::rename(backup, &root).unwrap();
    assert_eq!(svc.sync_from_log().unwrap(), index);
    svc.start_serving().unwrap();
    (dir, svc)
}

fn dispatch(svc: &DataService, opcode: rvisor_infra_data::Opcode, body: Vec<u8>) -> Vec<u8> {
    let mut out = BinWriter::new();
    svc.dispatch_frame(opcode, 0, 1, body, &mut out).0.unwrap();
    out.into_vec()
}

#[test]
fn replay_retries_a_blob_write_error() {
    use rvisor_infra_data::{BinReader, Opcode};
    let (_dir, svc) = replay_with_store_failure(ObjectKind::Ring, |wal, record| {
        append_create(wal, 2, ObjectKind::Counter);
        let mut add = BinWriter::new();
        add.write_u8(12);
        add.write_u64(2);
        add.write_i64(1);
        wal.append(add.as_slice()).unwrap();
        record.write_u8(3);
        record.write_u64(1);
        record.write_u32(1);
        record.write_u8(0);
        record.write_bytes(b"value");
    });
    let counter = dispatch(&svc, Opcode::CounterGet, 2u64.to_le_bytes().to_vec());
    assert_eq!(i64::from_le_bytes(counter.try_into().unwrap()), 1);
    let mut fetch = BinWriter::new();
    fetch.write_u64(1);
    fetch.write_str("");
    fetch.write_u64(0);
    fetch.write_u32(10);
    fetch.write_u32(0);
    fetch.write_u32(0);
    let page = dispatch(&svc, Opcode::RingFetch, fetch.into_vec());
    let mut r = BinReader::new(&page);
    assert_eq!(r.read_u64().unwrap(), 1);
    assert_eq!(r.read_u64().unwrap(), 1);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u64().unwrap(), 0);
    assert_eq!(r.read_bytes_slice().unwrap(), b"value");
    r.finish().unwrap();
}

#[test]
fn replay_retries_dict_delta_after_blob_write_error() {
    use rvisor_infra_data::{BinReader, Opcode};
    let (_dir, svc) = replay_with_store_failure(ObjectKind::Dict, |_, record| {
        record.write_u8(9);
        record.write_u64(1);
        record.write_u32(1);
        record.write_bytes(b"key");
        record.write_u8(0);
        record.write_u64(100);
        record.write_u32(0);
        record.write_u32(2);
        record.write_bytes(b"value");
    });
    let mut get = BinWriter::new();
    get.write_u64(1);
    get.write_u32(1);
    get.write_bytes(b"key");
    let page = dispatch(&svc, Opcode::DictGet, get.into_vec());
    let mut r = BinReader::new(&page);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u8().unwrap(), 1);
    r.read_u64().unwrap();
    assert_eq!(r.read_bytes_slice().unwrap(), b"value");
    r.finish().unwrap();
}

fn assert_malformed_record_undecodable_under_broken_store(
    kind: ObjectKind,
    expected_reason: &str,
    prepare: impl FnOnce(&mut BinWriter),
) {
    let dir = TempDirGuard::new("wal-malformed-broken-store");
    let root = dir.path().join("blobs");
    let store = rvisor_blob::LocalDirStore::open(&root).unwrap();
    let wal = Arc::new(LocalWalDataLog::in_memory());
    let svc = DataService::open(
        DataServiceConfig {
            blob_spill_threshold: 0,
            ..Default::default()
        },
        wal.clone(),
        Arc::new(store),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    append_create(&wal, 1, kind);
    svc.sync_from_log().unwrap();

    let mut record = BinWriter::new();
    prepare(&mut record);
    let index = wal.append(record.as_slice()).unwrap();

    // Break the blob store so any premature spill fails with a storage error.
    let backup = dir.path().join("backup");
    fs::rename(&root, &backup).unwrap();
    fs::write(&root, []).unwrap();

    let broken_err = svc.sync_from_log().unwrap_err();
    let broken_msg = broken_err.to_string();
    assert!(
        matches!(broken_err, DataError::InvalidFrame(_))
            && broken_msg.contains(&format!("index {index}:"))
            && broken_msg.contains(expected_reason),
        "expected undecodable InvalidFrame at index {index} ({expected_reason}) under broken blob store, got: {broken_err:?}"
    );

    // Restore the blob store and confirm the exact same decode error is reported.
    fs::remove_file(&root).unwrap();
    fs::rename(backup, &root).unwrap();
    let restored_err = svc.sync_from_log().unwrap_err();
    assert_eq!(restored_err, broken_err);
}

#[test]
fn broken_blob_store_does_not_mask_malformed_ring_append() {
    // Trailing garbage byte after a 1-item inline value that would spill.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Ring,
        "trailing bytes",
        |r| {
            r.write_u8(3); // WAL_CMD_RING_APPEND
            r.write_u64(1);
            r.write_u32(1);
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(0xAA);
        },
    );

    // 2-item batch where item 1 would spill and item 2 is truncated.
    assert_malformed_record_undecodable_under_broken_store(ObjectKind::Ring, "truncated", |r| {
        r.write_u8(3); // WAL_CMD_RING_APPEND
        r.write_u64(1);
        r.write_u32(2);
        r.write_u8(0);
        r.write_bytes(b"item-1-would-spill");
        r.write_u8(0);
        r.write_u32(10); // claims 10 bytes, provides only 2
        r.write_raw(b"ab");
    });

    // 2-item batch where item 1 would spill and item 2 has an unknown StoredValue tag.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Ring,
        "invalid WAL StoredValue tag 99",
        |r| {
            r.write_u8(3); // WAL_CMD_RING_APPEND
            r.write_u64(1);
            r.write_u32(2);
            r.write_u8(0);
            r.write_bytes(b"item-1-would-spill");
            r.write_u8(99);
        },
    );

    // 2-item batch where item 1 would spill and item 2 has a spilled tag with invalid BlobTag.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Ring,
        "invalid WAL StoredValue blob tag 255",
        |r| {
            r.write_u8(3); // WAL_CMD_RING_APPEND
            r.write_u64(1);
            r.write_u32(2);
            r.write_u8(0);
            r.write_bytes(b"item-1-would-spill");
            r.write_u8(1); // spilled
            r.write_u8(255); // invalid BlobTag
            r.write_raw(&[0u8; 32]);
            r.write_u32(4);
        },
    );
}

#[test]
fn broken_blob_store_does_not_mask_malformed_ring_append_inline() {
    // count == 1 with trailing garbage byte.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Ring,
        "trailing bytes",
        |r| {
            r.write_u8(20); // WAL_CMD_RING_APPEND_INLINE
            r.write_u64(1);
            r.write_u32(1);
            r.write_bytes(b"would-spill");
            r.write_u8(0xFF);
        },
    );

    // count == 2 where item 1 would spill and item 2 is truncated.
    assert_malformed_record_undecodable_under_broken_store(ObjectKind::Ring, "truncated", |r| {
        r.write_u8(20); // WAL_CMD_RING_APPEND_INLINE
        r.write_u64(1);
        r.write_u32(2);
        r.write_bytes(b"item-1-would-spill");
        r.write_u32(8);
        r.write_raw(b"hi");
    });
}

#[test]
fn broken_blob_store_does_not_mask_malformed_queue_put_v2() {
    // Standalone WAL_CMD_QUEUE_PUT_V2 with trailing garbage byte.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Queue,
        "trailing bytes",
        |r| {
            r.write_u8(25); // WAL_CMD_QUEUE_PUT_V2
            r.write_u64(1);
            r.write_u64(0);
            r.write_u64(0);
            r.write_u32(1);
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(0xEE);
        },
    );

    // Wrapped inside WAL_CMD_QUEUE_WITH_EXPIRY with trailing garbage byte.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Queue,
        "trailing bytes",
        |r| {
            r.write_u8(27); // WAL_CMD_QUEUE_WITH_EXPIRY
            r.write_u32(1);
            r.write_u64(42);
            r.write_u8(25); // WAL_CMD_QUEUE_PUT_V2
            r.write_u64(1);
            r.write_u64(0);
            r.write_u64(0);
            r.write_u32(1);
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(0xDD);
        },
    );

    // 2-item batch where item 1 would spill and item 2 has an unknown StoredValue tag.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Queue,
        "invalid WAL StoredValue tag 77",
        |r| {
            r.write_u8(25); // WAL_CMD_QUEUE_PUT_V2
            r.write_u64(1);
            r.write_u64(0);
            r.write_u64(0);
            r.write_u32(2);
            r.write_u8(0);
            r.write_bytes(b"item-1-would-spill");
            r.write_u8(77);
        },
    );
}

#[test]
fn broken_blob_store_does_not_mask_malformed_dict_records() {
    // WAL_CMD_DICT_PUT with trailing garbage byte.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Dict,
        "trailing bytes",
        |r| {
            r.write_u8(6); // WAL_CMD_DICT_PUT
            r.write_u64(1);
            r.write_u64(100);
            r.write_u32(1);
            r.write_bytes(b"k1");
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(0xCC);
        },
    );

    // WAL_CMD_DICT_PUT 2-pair batch where pair 1 would spill and pair 2 is truncated.
    assert_malformed_record_undecodable_under_broken_store(ObjectKind::Dict, "truncated", |r| {
        r.write_u8(6); // WAL_CMD_DICT_PUT
        r.write_u64(1);
        r.write_u64(100);
        r.write_u32(2);
        r.write_bytes(b"k1");
        r.write_u8(0);
        r.write_bytes(b"would-spill");
        r.write_bytes(b"k2");
        r.write_u8(0);
        r.write_u32(10);
        r.write_raw(b"xy");
    });

    // WAL_CMD_DICT_MERGE_DELTA with trailing garbage byte.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Dict,
        "trailing bytes",
        |r| {
            r.write_u8(9); // WAL_CMD_DICT_MERGE_DELTA
            r.write_u64(1);
            r.write_u32(1);
            r.write_bytes(b"k1");
            r.write_u8(0);
            r.write_u64(100);
            r.write_u32(0);
            r.write_u32(2);
            r.write_bytes(b"would-spill");
            r.write_u8(0xBB);
        },
    );

    // WAL_CMD_DICT_MERGE_DELTA 2-delta batch where delta 2 is truncated after delta 1.
    assert_malformed_record_undecodable_under_broken_store(ObjectKind::Dict, "truncated", |r| {
        r.write_u8(9); // WAL_CMD_DICT_MERGE_DELTA
        r.write_u64(1);
        r.write_u32(2);
        r.write_bytes(b"k1");
        r.write_u8(0);
        r.write_u64(100);
        r.write_u32(0);
        r.write_u32(2);
        r.write_bytes(b"would-spill");
        r.write_bytes(b"k2");
        r.write_u8(0);
        r.write_u64(101);
        r.write_u32(0);
        r.write_u32(2);
        r.write_u32(10); // claims 10 bytes, provides only 2
        r.write_raw(b"xy");
    });

    // WAL_CMD_DICT_TX: valid Put op followed by invalid op tag.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Dict,
        "invalid WAL_CMD_DICT_TX op 99",
        |r| {
            r.write_u8(10); // WAL_CMD_DICT_TX
            r.write_u64(1);
            r.write_u64(100);
            r.write_u32(2);
            r.write_u8(1); // Put
            r.write_bytes(b"k1");
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(99); // invalid op
            r.write_bytes(b"k2");
        },
    );

    // WAL_CMD_DICT_TX: valid Put op followed by trailing garbage byte.
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Dict,
        "trailing bytes",
        |r| {
            r.write_u8(10); // WAL_CMD_DICT_TX
            r.write_u64(1);
            r.write_u64(100);
            r.write_u32(1);
            r.write_u8(1); // Put
            r.write_bytes(b"k1");
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(0xAA);
        },
    );
}

#[test]
fn broken_blob_store_does_not_mask_malformed_future_resolve() {
    assert_malformed_record_undecodable_under_broken_store(
        ObjectKind::Future,
        "trailing bytes",
        |r| {
            r.write_u8(17); // WAL_CMD_FUTURE_RESOLVE
            r.write_u64(1);
            r.write_u64(100);
            r.write_u8(0);
            r.write_u32(0);
            r.write_u8(0);
            r.write_bytes(b"would-spill");
            r.write_u8(0x99);
        },
    );
}
