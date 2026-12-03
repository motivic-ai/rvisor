//! Issue #2346: a write of nothing (empty QueuePut, RingAppend, DictPut, DictDelete) must settle
//! an earlier committed write to the same object before answering from the primitive's state.
use super::*;

fn stale_ring_tail_seq(c: &mut DataClient, object_id: u64) -> u64 {
    let hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: FLAG_STALE_OK,
        opcode: Opcode::RingStats as u16,
        status: 0,
        stream_id: 1,
        payload_len: 8,
    };
    let mut raw = hdr.encode().to_vec();
    raw.extend_from_slice(&object_id.to_le_bytes());
    c.write_raw_bytes(&raw).expect("write stale RingStats");
    let (resp_hdr, body) = c
        .read_raw_unvalidated()
        .expect("read stale RingStats")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, 0, "stale RingStats failed: {resp_hdr:?}");
    let mut r = BinReader::new(&body);
    let _earliest_seq = r.read_u64().unwrap();
    r.read_u64().unwrap()
}

#[test]
fn empty_queue_put_settles_parked_committed_put() {
    let (cl, leader, followers) = cluster_with_short_write_wait("empty-qput");
    let (_server, mut client) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&client);

    let q = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "empty", "queue"))
        .unwrap()
        .object_id;
    let idx = cl.replicas[&leader].raft.applied_index();

    set_partitioned(&cl, &followers, true);
    assert!(matches!(
        client.queue_put_batch(q, &["late"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &followers, idx, 1);

    let mut observer = cl.replicas[&followers[0]].client();
    bound_client_waits(&observer);
    let visible = observer.queue_peek(q, None, 10, 64, true).unwrap().entries;
    assert_eq!(visible.len(), 1);

    let resp = client.queue_put_batch::<&str>(q, &[], true).unwrap();
    assert_eq!(resp.first_seq, 1);
    assert_eq!(resp.last_seq, 1);
    assert_eq!(
        resp.backlog, 1,
        "empty QueuePut must settle the parked committed put before reporting backlog"
    );
}

#[test]
fn empty_ring_append_settles_parked_committed_append() {
    let (cl, leader, followers) = cluster_with_short_write_wait("empty-ring");
    let (_server, mut client) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&client);

    let r = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "empty", "ring"))
        .unwrap()
        .object_id;
    let idx = cl.replicas[&leader].raft.applied_index();

    set_partitioned(&cl, &followers, true);
    assert!(matches!(
        client.ring_append_batch(r, &["late"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &followers, idx, 1);

    let mut observer = cl.replicas[&followers[0]].client();
    bound_client_waits(&observer);
    assert_eq!(stale_ring_tail_seq(&mut observer, r), 1);

    let resp = client.ring_append_batch::<&str>(r, &[], true).unwrap();
    assert_eq!(resp.first_seq, 1);
    assert_eq!(resp.last_seq, 1);
    assert_eq!(
        resp.tail_seq, 1,
        "empty RingAppend must settle the parked committed append before reporting tail_seq"
    );
}

#[test]
fn empty_dict_put_settles_parked_committed_put() {
    let (cl, leader, followers) = cluster_with_short_write_wait("empty-dput");
    let (_server, mut client) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&client);

    let d = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "empty",
            "dict-put",
        ))
        .unwrap()
        .object_id;
    let idx = cl.replicas[&leader].raft.applied_index();

    set_partitioned(&cl, &followers, true);
    assert!(matches!(
        client.dict_put(d, &[("k", "v")], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &followers, idx, 1);

    let mut observer = cl.replicas[&followers[0]].client();
    bound_client_waits(&observer);
    let follower_item = observer
        .dict_get(d, &["k"], true)
        .unwrap()
        .pop()
        .unwrap()
        .expect("follower must see committed DictPut");
    assert_eq!(follower_item.value, b"v");
    assert_eq!(follower_item.version, 1);

    let (version, written) = client.dict_put::<&str, &str>(d, &[], true).unwrap();
    assert_eq!(written, 0);
    assert_eq!(
        version, 1,
        "empty DictPut must settle the parked committed put before reporting version"
    );

    let leader_item = client
        .dict_get(d, &["k"], true)
        .unwrap()
        .pop()
        .unwrap()
        .expect("leader local state must have settled the parked DictPut");
    assert_eq!(leader_item.value, b"v");
}

#[test]
fn empty_dict_delete_settles_parked_committed_put() {
    let (cl, leader, followers) = cluster_with_short_write_wait("empty-ddel");
    let (_server, mut client) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&client);

    let d = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "empty",
            "dict-del",
        ))
        .unwrap()
        .object_id;
    let idx = cl.replicas[&leader].raft.applied_index();

    set_partitioned(&cl, &followers, true);
    assert!(matches!(
        client.dict_put(d, &[("k", "v")], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &followers, idx, 1);

    let mut observer = cl.replicas[&followers[0]].client();
    bound_client_waits(&observer);
    let follower_item = observer
        .dict_get(d, &["k"], true)
        .unwrap()
        .pop()
        .unwrap()
        .expect("follower must see committed DictPut");
    assert_eq!(follower_item.value, b"v");
    assert_eq!(follower_item.version, 1);

    let (deleted, version) = client.dict_delete::<&str>(d, &[], true).unwrap();
    assert_eq!(deleted, 0);
    assert_eq!(
        version, 1,
        "empty DictDelete must settle the parked committed put before reporting version"
    );

    let leader_item = client
        .dict_get(d, &["k"], true)
        .unwrap()
        .pop()
        .unwrap()
        .expect("leader local state must have settled the parked DictPut");
    assert_eq!(leader_item.value, b"v");
}
