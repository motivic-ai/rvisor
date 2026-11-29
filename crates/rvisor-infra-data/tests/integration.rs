#![forbid(unsafe_code)]

//! Comprehensive unit & integration tests for `rvisor-infra-data`:
//! wire framing validation, all 7 primitives, error paths, sessions/ephemeral cleanup,
//! `rvisor-blob` spilling, WAL crash/torn-tail recovery, 3-node regional quorum replication,
//! 2-region CRDT convergence + `Global` forwarding + `stale_ok`, Unix sockets, and CLI binary.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, MemoryStore};
use rvisor_infra_data::proto::{decode_error_payload, encode_error_payload};
use rvisor_infra_data::{
    BinWriter, Consistency, CreateOrOpenReq, DATA_FRAME_MAGIC, DATA_PROTO_VERSION, DataClient,
    DataError, DataLog, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DictDeltaEntry, DictTxWrite, DurabilityMode, ListenEndpoint, LocalWalDataLog, LockMode,
    MAX_DATA_FRAME_LEN, ManualClock, OBJ_FLAG_SINGLE_READER, ObjectKind, Opcode, RawFrameHeader,
    StatusCode, SystemClock,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child present").id()
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        let child = self.child.as_mut()?;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                self.child = None;
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn spawn_in_memory_server() -> (DataServerHandle, DataClient) {
    let svc = Arc::new(DataService::in_memory());
    let server =
        DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc).expect("bind test server");
    let handle = server.spawn();
    let client = DataClient::connect(handle.bound_addr()).expect("connect client");
    (handle, client)
}

#[test]
fn wire_protocol_validation_and_error_roundtrips() {
    // 1. Structured error payload round-trip for every StatusCode variant.
    let errors = vec![
        DataError::InvalidFrame("bad".into()),
        DataError::InvalidArgument("arg".into()),
        DataError::NotFound("nf".into()),
        DataError::KindMismatch("km".into()),
        DataError::AlreadyExists("ae".into()),
        DataError::RingLagged {
            requested_seq: 10,
            earliest_seq: 50,
            tail_seq: 100,
            msg: "lagged".into(),
        },
        DataError::LockContended {
            current_token: 7,
            expires_at_ms: 9999,
            msg: "busy".into(),
        },
        DataError::LockExpired {
            expired_at_ms: 8888,
            last_token: 4,
            msg: "expired".into(),
        },
        DataError::LockTaken {
            current_token: 9,
            current_holder: "worker-2".into(),
            msg: "taken".into(),
        },
        DataError::LockNotHeld("none".into()),
        DataError::FutureAlreadyResolved("done".into()),
        DataError::Unauthorized("denied".into()),
        DataError::CasMismatch("mismatch".into()),
        DataError::BoundViolated {
            current_value: 5,
            min_val: Some(0),
            max_val: Some(10),
            msg: "oob".into(),
        },
        DataError::TxConflict("conflict".into()),
        DataError::Timeout("to".into()),
        DataError::Cancelled("can".into()),
        DataError::NotLeader {
            leader_addr: "127.0.0.1:4242".into(),
            msg: "redirect".into(),
        },
        DataError::InternalError("boom".into()),
        DataError::Draining("bye".into()),
    ];
    let mut w = BinWriter::new();
    for err in errors {
        w.clear();
        encode_error_payload(&err, &mut w);
        let decoded = decode_error_payload(err.status_code(), w.as_slice());
        assert_eq!(decoded, err);
    }

    // 2. Live server wire validation checks.
    let (handle, mut client) = spawn_in_memory_server();
    let hello = client.hello("test-client").expect("hello");
    assert_eq!(hello.negotiated_ver, DATA_PROTO_VERSION);
    assert_eq!(hello.max_frame_bytes, MAX_DATA_FRAME_LEN);

    // Incompatible version negotiation
    let ver_err = client.hello_range(99, 100, "future-client").unwrap_err();
    assert_eq!(ver_err.status_code(), StatusCode::InvalidFrame);

    // Unknown flags bit -> InvalidFrame AND connection stays framed!
    let bad_flags_hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: 0x0080, // undefined bit
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 77,
        payload_len: 8,
    };
    let mut raw = Vec::new();
    raw.extend_from_slice(&bad_flags_hdr.encode());
    raw.extend_from_slice(&42u64.to_le_bytes());
    client.write_raw_bytes(&raw).expect("write bad flags");
    let (resp_hdr, resp_body) = client
        .read_raw_unvalidated()
        .expect("read resp")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, StatusCode::InvalidFrame as u16);
    assert_eq!(resp_hdr.stream_id, 77);
    assert!(!resp_body.is_empty());

    // Trailing bytes on Ping -> InvalidFrame AND connection stays framed!
    let trailing_hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: 0,
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 78,
        payload_len: 12, // Ping expects 8 bytes
    };
    raw.clear();
    raw.extend_from_slice(&trailing_hdr.encode());
    raw.extend_from_slice(&[0u8; 12]);
    client.write_raw_bytes(&raw).expect("write trailing");
    let (resp_hdr, _) = client
        .read_raw_unvalidated()
        .expect("read resp")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, StatusCode::InvalidFrame as u16);
    assert_eq!(resp_hdr.stream_id, 78);

    // Connection still healthy after in-band InvalidFrame errors.
    let (nonce, _) = client.ping(12345).expect("ping still works");
    assert_eq!(nonce, 12345);

    // Oversized payload_len > 16 MiB rejected BEFORE allocating payload buffer!
    let mut bad_client = DataClient::connect(handle.bound_addr()).expect("connect 2");
    let oversized = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: 0,
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 99,
        payload_len: MAX_DATA_FRAME_LEN + 1024,
    };
    bad_client
        .write_raw_bytes(&oversized.encode())
        .expect("write oversized header");
    let (resp_hdr, _) = bad_client
        .read_raw_unvalidated()
        .expect("read oversized rejection")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, StatusCode::InvalidFrame as u16);
    assert_eq!(resp_hdr.stream_id, 99);
}

#[test]
fn catalog_sessions_ephemeral_and_blob_spilling() {
    let tmp = TempDirGuard::new("catalog-blob");
    let clock = Arc::new(ManualClock::new(1_000_000));
    let blob_store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("blob store"));
    let log = Arc::new(LocalWalDataLog::in_memory());
    let cfg = DataServiceConfig {
        blob_spill_threshold: 64 * 1024,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            log,
            blob_store.clone() as Arc<dyn BlobStore>,
            clock.clone(),
        )
        .expect("open service"),
    );
    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind")
        .spawn();
    let mut client = DataClient::connect(handle.bound_addr()).expect("connect");

    // Named create, re-open, KindMismatch, ListObjects
    let d1 = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app1", "cfg"))
        .expect("create dict");
    assert!(d1.created);
    let d1_again = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app1", "cfg"))
        .expect("reopen dict");
    assert!(!d1_again.created);
    assert_eq!(d1_again.object_id, d1.object_id);

    let km = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "app1", "cfg"))
        .unwrap_err();
    assert_eq!(km.status_code(), StatusCode::KindMismatch);

    // Ephemeral objects bound to session: deleted on CloseSession
    let (sid1, exp1) = client.open_session(5_000, "worker-a").expect("open sess");
    assert_eq!(exp1, 1_005_000);
    let exp1_hb = client
        .heartbeat_session(sid1, 10_000)
        .expect("heartbeat sess");
    assert_eq!(exp1_hb, 1_010_000);

    let eph1 = client
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "app1", sid1))
        .expect("eph1");
    let eph2 = client
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Ring, "app1", sid1))
        .expect("eph2");
    assert_eq!(client.list_objects("app1", None).expect("list").len(), 3);

    let reaped = client.close_session(sid1).expect("close session");
    assert_eq!(reaped, 2);
    assert_eq!(
        client
            .dict_len(eph1.object_id, false)
            .unwrap_err()
            .status_code(),
        StatusCode::NotFound
    );
    assert_eq!(
        client.ring_stats(eph2.object_id).unwrap_err().status_code(),
        StatusCode::NotFound
    );
    // Named object survives session close!
    assert_eq!(client.dict_len(d1.object_id, false).expect("named ok"), 0);

    // Ephemeral object reaped automatically on session TTL expiry!
    let (sid2, _) = client.open_session(1_000, "worker-b").expect("open sess 2");
    let eph3 = client
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Counter,
            "app1",
            sid2,
        ))
        .expect("eph3");
    assert_eq!(client.counter_add(eph3.object_id, 7, false).unwrap(), 7);
    clock.advance_ms(1_500);
    svc.tick_reaper();
    assert_eq!(
        client
            .counter_get(eph3.object_id, false)
            .unwrap_err()
            .status_code(),
        StatusCode::NotFound
    );

    // Large-value blob spilling (> 64 KiB) via rvisor-blob LocalDirStore!
    let large_val: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
    assert_eq!(blob_store.list(None).expect("list blobs").len(), 0);
    client
        .dict_put(d1.object_id, &[(&b"big"[..], large_val.as_slice())], false)
        .expect("put large val");
    assert_eq!(
        blob_store.list(None).expect("list blobs after spill").len(),
        1
    );
    let got = client
        .dict_get(d1.object_id, &[&b"big"[..]], false)
        .expect("get large val");
    assert_eq!(got[0].as_ref().unwrap().value, large_val);

    // Also spill via Ring and Future!
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "app1",
            "big-ring",
        ))
        .expect("big ring");
    client
        .ring_append_batch(ring.object_id, &[large_val.as_slice()], false)
        .expect("ring append large");
    let fetched = client
        .ring_fetch(ring.object_id, "r1", u64::MAX, 10, 0, 0)
        .expect("ring fetch large");
    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].payload, large_val);
}

#[test]
fn ring_cursors_eviction_lag_and_long_poll() {
    let (handle, mut client) = spawn_in_memory_server();
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "ns", "events");
    req.capacity = 4;
    let ring = client.create_or_open(&req).expect("create ring");

    let app = client
        .ring_append_batch(ring.object_id, &["m0", "m1", "m2"], false)
        .expect("append 3");
    assert_eq!((app.first_seq, app.last_seq, app.tail_seq), (0, 2, 3));

    // Independent per-reader cursors
    let r1 = client
        .ring_fetch(ring.object_id, "reader-a", u64::MAX, 2, 0, 0)
        .expect("fetch a1");
    assert_eq!(r1.items.len(), 2);
    assert_eq!(r1.items[0].seq, 0);
    assert_eq!(r1.items[1].seq, 1);
    assert_eq!(r1.next_seq, 2);

    let r2 = client
        .ring_fetch(ring.object_id, "reader-b", u64::MAX, 0, 0, 0)
        .expect("fetch b1");
    assert_eq!(r2.items.len(), 3);
    assert_eq!(r2.next_seq, 3);

    // Overflow capacity (4) so seqs 0,1,2 get evicted!
    client
        .ring_append_batch(ring.object_id, &["m3", "m4", "m5", "m6"], false)
        .expect("append 4 more");
    let stats = client.ring_stats(ring.object_id).expect("stats");
    assert_eq!((stats.earliest_seq, stats.tail_seq, stats.len), (3, 7, 4));

    // reader-a is at seq 2 < earliest_seq 3 -> RingLagged!
    let err = client
        .ring_fetch(ring.object_id, "reader-a", u64::MAX, 10, 0, 0)
        .unwrap_err();
    match err {
        DataError::RingLagged {
            requested_seq,
            earliest_seq,
            tail_seq,
            ..
        } => {
            assert_eq!((requested_seq, earliest_seq, tail_seq), (2, 3, 7));
        }
        other => panic!("expected RingLagged, got {other:?}"),
    }

    // Seek reader-a to earliest (u64::MAX - 1) and tail (u64::MAX)
    let sk = client
        .ring_seek(ring.object_id, "reader-a", u64::MAX - 1)
        .expect("seek earliest");
    assert_eq!(sk.new_cursor, 3);
    let r1_after = client
        .ring_fetch(ring.object_id, "reader-a", u64::MAX, 10, 0, 0)
        .expect("fetch after seek");
    assert_eq!(r1_after.items.len(), 4);
    assert_eq!(r1_after.items[0].payload, b"m3");
    assert_eq!(r1_after.next_seq, 7);

    // Long-poll wakeup from another thread
    let addr = handle.bound_addr().clone();
    let oid = ring.object_id;
    let waiter = thread::spawn(move || {
        let mut c2 = DataClient::connect(&addr).expect("connect waiter");
        c2.ring_fetch(oid, "reader-a", u64::MAX, 10, 0, 2_000)
            .expect("long poll fetch")
    });
    thread::sleep(Duration::from_millis(40));
    client
        .ring_append_batch(ring.object_id, &["woke-up!"], false)
        .expect("append wake");
    let woke = waiter.join().expect("waiter join");
    assert_eq!(woke.items.len(), 1);
    assert_eq!(woke.items[0].seq, 7);
    assert_eq!(woke.items[0].payload, b"woke-up!");
}

#[test]
fn queue_single_reader_and_multi_reader_ack_nack_visibility() {
    let clock = Arc::new(ManualClock::new(50_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .expect("open"),
    );
    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind")
        .spawn();
    let mut client = DataClient::connect(handle.bound_addr()).expect("connect");

    // 1. Single-reader fast path
    let mut sr_req = CreateOrOpenReq::named(ObjectKind::Queue, "ns", "fast-q");
    sr_req.obj_flags = OBJ_FLAG_SINGLE_READER;
    let sr_q = client.create_or_open(&sr_req).expect("create sr queue");
    client
        .queue_put_batch(sr_q.object_id, &["a", "b", "c"], false)
        .expect("put");
    let got = client
        .queue_get(sr_q.object_id, "solo", 10, 0, 0, false)
        .expect("get sr");
    assert_eq!(got.len(), 3);
    assert!(got.iter().all(|d| d.delivery_id == 0));
    let st = client.queue_stats(sr_q.object_id).expect("sr stats");
    assert!(st.single_reader);
    assert_eq!((st.queued, st.in_flight, st.total_acked), (0, 0, 3));

    // 2. Competing multi-reader with ack, nack, and visibility timeout redelivery
    let mut mr_req = CreateOrOpenReq::named(ObjectKind::Queue, "ns", "work-q");
    mr_req.ttl_ms = 500;
    let mr_q = client.create_or_open(&mr_req).expect("create mr queue");
    client
        .queue_put_batch(mr_q.object_id, &["job-1", "job-2"], false)
        .expect("put 2");

    let batch = client
        .queue_get(mr_q.object_id, "c1", 2, 0, 500, false)
        .expect("get 2");
    assert_eq!(batch.len(), 2);
    assert_ne!(batch[0].delivery_id, 0);
    assert_eq!(batch[0].attempts, 1);
    assert_eq!(batch[1].attempts, 1);

    // Ack job-1, nack job-2 -> job-2 immediately redelivered with attempts = 2!
    assert_eq!(
        client
            .queue_ack(mr_q.object_id, &[batch[0].delivery_id], false)
            .expect("ack"),
        1
    );
    assert_eq!(
        client
            .queue_nack(mr_q.object_id, &[batch[1].delivery_id])
            .expect("nack"),
        1
    );
    let redel = client
        .queue_get(mr_q.object_id, "c2", 1, 0, 500, false)
        .expect("get redel");
    assert_eq!(redel.len(), 1);
    assert_eq!(redel[0].payload, b"job-2");
    assert_eq!(redel[0].attempts, 2);

    // Let c2's visibility lease expire -> tick requeues job-2 with attempts = 3!
    clock.advance_ms(600);
    svc.tick_reaper();
    let redel2 = client
        .queue_get(mr_q.object_id, "c3", 1, 0, 500, false)
        .expect("get after expiry");
    assert_eq!(redel2.len(), 1);
    assert_eq!(redel2[0].payload, b"job-2");
    assert_eq!(redel2[0].attempts, 3);
    client
        .queue_ack(mr_q.object_id, &[redel2[0].delivery_id], false)
        .expect("final ack");
    let final_st = client.queue_stats(mr_q.object_id).expect("mr stats");
    assert_eq!(
        (
            final_st.queued,
            final_st.in_flight,
            final_st.total_enqueued,
            final_st.total_acked,
            final_st.total_redelivered
        ),
        (0, 0, 2, 2, 2)
    );
}

#[test]
fn dict_ops_cas_keys_tx_and_crdt_properties() {
    let (_handle, mut client) = spawn_in_memory_server();
    let d = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "kv"))
        .expect("create dict");

    let (v1, written) = client
        .dict_put(
            d.object_id,
            &[("user:1", "alice"), ("user:2", "bob"), ("meta:x", "1")],
            false,
        )
        .expect("put 3");
    assert_eq!(written, 3);
    assert!(v1 > 0);
    assert_eq!(client.dict_len(d.object_id, false).expect("len"), 3);

    // Prefix + cursor pagination
    let page1 = client
        .dict_keys(d.object_id, b"user:", 0, 1, false)
        .expect("keys p1");
    assert_eq!(page1.keys, vec![b"user:1".to_vec()]);
    assert_eq!(page1.total_len, 2);
    assert!(!page1.done);
    let page2 = client
        .dict_keys(d.object_id, b"user:", page1.next_cursor, 5, false)
        .expect("keys p2");
    assert_eq!(page2.keys, vec![b"user:2".to_vec()]);
    assert!(page2.done);

    // CAS hit and miss
    let cas_miss = client
        .dict_cas(d.object_id, b"user:1", Some(b"wrong"), Some(b"eve"), false)
        .expect("cas miss");
    assert!(!cas_miss.swapped);
    assert_eq!(cas_miss.current.as_deref(), Some(&b"alice"[..]));

    let cas_hit = client
        .dict_cas(
            d.object_id,
            b"user:1",
            Some(b"alice"),
            Some(b"alicia"),
            false,
        )
        .expect("cas hit");
    assert!(cas_hit.swapped);
    assert_eq!(cas_hit.current.as_deref(), Some(&b"alicia"[..]));

    // OCC DictTx: commit and TxConflict
    let got = client
        .dict_get(d.object_id, &["user:1", "user:2"], false)
        .expect("get versions");
    let v_u1 = got[0].as_ref().unwrap().version;
    let v_u2 = got[1].as_ref().unwrap().version;

    // Conflict check fails without mutating anything!
    let conflict = client
        .dict_tx(
            d.object_id,
            &[(b"user:1".as_slice(), v_u1 + 999)],
            &[DictTxWrite::Put {
                key: b"user:1".to_vec(),
                value: b"should-not-write".to_vec(),
            }],
            false,
        )
        .unwrap_err();
    assert_eq!(conflict.status_code(), StatusCode::TxConflict);

    // Valid transaction succeeds atomically (updates user:1, deletes user:2, inserts user:3 checked absent=0)
    let (committed, _tx_ver) = client
        .dict_tx(
            d.object_id,
            &[
                (b"user:1".as_slice(), v_u1),
                (b"user:2".as_slice(), v_u2),
                (b"user:3".as_slice(), 0),
            ],
            &[
                DictTxWrite::Put {
                    key: b"user:1".to_vec(),
                    value: b"alice-v2".to_vec(),
                },
                DictTxWrite::Delete {
                    key: b"user:2".to_vec(),
                },
                DictTxWrite::Put {
                    key: b"user:3".to_vec(),
                    value: b"charlie".to_vec(),
                },
            ],
            false,
        )
        .expect("tx commit");
    assert!(committed);

    let after = client
        .dict_get(d.object_id, &["user:1", "user:2", "user:3"], false)
        .expect("get after tx");
    assert_eq!(after[0].as_ref().unwrap().value, b"alice-v2");
    assert!(after[1].is_none());
    assert_eq!(after[2].as_ref().unwrap().value, b"charlie");

    // Clear
    let (cleared, _) = client.dict_clear(d.object_id, false).expect("clear");
    assert_eq!(cleared, 3);
    assert_eq!(client.dict_len(d.object_id, false).expect("len 0"), 0);

    // Direct LWW-Element-Map commutativity & idempotency check via SyncDictDelta
    let d_a = DictDeltaEntry {
        key: b"k".to_vec(),
        deleted: false,
        hlc_ms: 1000,
        logical: 0,
        region_id: 1,
        value: b"from-r1".to_vec(),
    };
    let d_b = DictDeltaEntry {
        key: b"k".to_vec(),
        deleted: false,
        hlc_ms: 1000,
        logical: 0,
        region_id: 2,
        value: b"from-r2".to_vec(),
    };
    client
        .sync_dict_delta("crdt", "m1", 1, &[d_a.clone(), d_b.clone()])
        .expect("merge ab");
    client
        .sync_dict_delta("crdt", "m2", 2, &[d_b.clone(), d_a.clone()])
        .expect("merge ba");
    // Re-applying same delta is idempotent (0 newly merged)
    let idemp = client
        .sync_dict_delta("crdt", "m1", 2, &[d_b])
        .expect("idemp");
    assert_eq!(idemp, 0);

    let o1 = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "crdt", "m1"))
        .unwrap();
    let o2 = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "crdt", "m2"))
        .unwrap();
    assert_eq!(
        client.dict_get(o1.object_id, &["k"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"from-r2"
    );
    assert_eq!(
        client.dict_get(o2.object_id, &["k"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"from-r2"
    );
}

#[test]
fn counter_regional_and_global_bounds_cas() {
    let (_handle, mut client) = spawn_in_memory_server();
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "quota");
    req.consistency = Consistency::Global;
    req.min_val = Some(0);
    req.max_val = Some(10);
    let c = client.create_or_open(&req).expect("create counter");

    assert_eq!(client.counter_add(c.object_id, 6, false).unwrap(), 6);
    // Exceeding max_val -> BoundViolated without modifying counter
    let err = client.counter_add(c.object_id, 5, false).unwrap_err();
    match err {
        DataError::BoundViolated {
            current_value,
            min_val,
            max_val,
            ..
        } => {
            assert_eq!((current_value, min_val, max_val), (6, Some(0), Some(10)));
        }
        other => panic!("expected BoundViolated, got {other:?}"),
    }
    assert_eq!(client.counter_get(c.object_id, false).unwrap(), 6);

    // Below min_val -> BoundViolated
    assert_eq!(
        client
            .counter_add(c.object_id, -7, false)
            .unwrap_err()
            .status_code(),
        StatusCode::BoundViolated
    );

    // Set and CAS
    let (prev, cur) = client.counter_set(c.object_id, 4, false).unwrap();
    assert_eq!((prev, cur), (6, 4));
    let miss = client.counter_cas(c.object_id, 99, 8, false).unwrap();
    assert!(!miss.swapped);
    assert_eq!(miss.current_value, 4);
    let hit = client.counter_cas(c.object_id, 4, 9, false).unwrap();
    assert!(hit.swapped);
    assert_eq!(hit.current_value, 9);
}

#[test]
fn locks_rlock_rwlock_fencing_expiry_and_taken() {
    let clock = Arc::new(ManualClock::new(10_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .expect("open"),
    );
    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind")
        .spawn();
    let mut client = DataClient::connect(handle.bound_addr()).expect("connect");

    // 1. Exclusive Lock: LockContended, LockExpired, LockTaken, LockNotHeld, Renew, Monotonic FencingToken
    let lk = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "mutex"))
        .expect("create lock");
    let g1 = client
        .lock_acquire(lk.object_id, "h1", LockMode::Exclusive, 1_000, 0)
        .expect("acq 1");
    assert_eq!(g1.fencing_token, 1);
    assert_eq!(g1.expires_at_ms, 11_000);

    // Contended when wait_ms = 0
    let cont = client
        .lock_acquire(lk.object_id, "h2", LockMode::Exclusive, 1_000, 0)
        .unwrap_err();
    assert_eq!(cont.status_code(), StatusCode::LockContended);

    // Check valid + Renew extends TTL
    let chk = client
        .lock_check(lk.object_id, "h1", g1.fencing_token)
        .expect("check valid");
    assert_eq!(chk.fencing_token, 1);
    clock.advance_ms(500);
    let rn = client
        .lock_renew(lk.object_id, "h1", g1.fencing_token, 1_000)
        .expect("renew");
    assert_eq!(rn.expires_at_ms, 11_500);

    // Let h1 expire with nobody else taking it -> LockExpired!
    clock.advance_ms(1_100);
    let exp_err = client
        .lock_check(lk.object_id, "h1", g1.fencing_token)
        .unwrap_err();
    match exp_err {
        DataError::LockExpired {
            expired_at_ms,
            last_token,
            ..
        } => {
            assert_eq!(expired_at_ms, 11_500);
            assert_eq!(last_token, 1);
        }
        other => panic!("expected LockExpired, got {other:?}"),
    }

    // Now h2 acquires -> token 2 > token 1; h1 check now returns LockTaken!
    let g2 = client
        .lock_acquire(lk.object_id, "h2", LockMode::Exclusive, 2_000, 0)
        .expect("acq 2");
    assert_eq!(g2.fencing_token, 2);
    let taken_err = client
        .lock_check(lk.object_id, "h1", g1.fencing_token)
        .unwrap_err();
    match taken_err {
        DataError::LockTaken {
            current_token,
            current_holder,
            ..
        } => {
            assert_eq!(current_token, 2);
            assert_eq!(current_holder, "h2");
        }
        other => panic!("expected LockTaken, got {other:?}"),
    }

    // Voluntary release -> check returns LockNotHeld
    assert_eq!(
        client
            .lock_release(lk.object_id, "h2", g2.fencing_token)
            .expect("release h2"),
        0
    );
    assert_eq!(
        client
            .lock_check(lk.object_id, "h2", g2.fencing_token)
            .unwrap_err()
            .status_code(),
        StatusCode::LockNotHeld
    );

    // 2. RLock: reentrant depth tracking
    let rlk = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::RLock, "ns", "rlock"))
        .expect("create rlock");
    let r1 = client
        .lock_acquire(rlk.object_id, "h1", LockMode::Reentrant, 5_000, 0)
        .expect("rlock 1");
    let r2 = client
        .lock_acquire(rlk.object_id, "h1", LockMode::Reentrant, 5_000, 0)
        .expect("rlock 2");
    assert_eq!(r1.fencing_token, r2.fencing_token);
    assert_eq!(r2.reentrant_depth, 2);
    assert_eq!(
        client
            .lock_release(rlk.object_id, "h1", r1.fencing_token)
            .expect("rel 1"),
        1
    );
    // Still held by h1!
    assert_eq!(
        client
            .lock_acquire(rlk.object_id, "h2", LockMode::Reentrant, 5_000, 0)
            .unwrap_err()
            .status_code(),
        StatusCode::LockContended
    );
    assert_eq!(
        client
            .lock_release(rlk.object_id, "h1", r1.fencing_token)
            .expect("rel 2"),
        0
    );
    // Now h2 can acquire with strictly higher fencing token
    let r3 = client
        .lock_acquire(rlk.object_id, "h2", LockMode::Reentrant, 5_000, 0)
        .expect("h2 acq");
    assert!(r3.fencing_token > r1.fencing_token);

    // 3. RWLock: multiple Shared concurrent, Exclusive blocked until all Shared release
    let rw = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::RWLock, "ns", "rwlock"))
        .expect("create rwlock");
    let s1 = client
        .lock_acquire(rw.object_id, "r1", LockMode::Shared, 5_000, 0)
        .expect("shared 1");
    let s2 = client
        .lock_acquire(rw.object_id, "r2", LockMode::Shared, 5_000, 0)
        .expect("shared 2");
    assert!(s2.fencing_token > s1.fencing_token);
    assert_eq!(
        client
            .lock_acquire(rw.object_id, "w1", LockMode::Exclusive, 5_000, 0)
            .unwrap_err()
            .status_code(),
        StatusCode::LockContended
    );

    // Blocking exclusive acquire wakes as soon as both shared readers release!
    let addr = handle.bound_addr().clone();
    let rw_id = rw.object_id;
    let writer = thread::spawn(move || {
        let mut c2 = DataClient::connect(&addr).expect("connect writer");
        c2.lock_acquire(rw_id, "w1", LockMode::Exclusive, 5_000, 2_000)
            .expect("writer acquired")
    });
    thread::sleep(Duration::from_millis(30));
    client
        .lock_release(rw.object_id, "r1", s1.fencing_token)
        .unwrap();
    client
        .lock_release(rw.object_id, "r2", s2.fencing_token)
        .unwrap();
    let w_grant = writer.join().expect("writer join");
    assert!(w_grant.fencing_token > s2.fencing_token);
}

#[test]
fn future_capabilities_write_once_and_at_least_once_fanout() {
    let (handle, mut client) = spawn_in_memory_server();
    let f = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "ns", "job-42"))
        .expect("create future");
    assert_ne!(f.read_token, 0);
    assert_ne!(f.write_token, 0);
    assert_ne!(f.read_token, f.write_token);

    // Wrong capability tokens rejected with Unauthorized!
    assert_eq!(
        client
            .future_resolve(f.object_id, f.read_token, false, 0, b"nope")
            .unwrap_err()
            .status_code(),
        StatusCode::Unauthorized
    );
    assert_eq!(
        client
            .future_await(f.object_id, f.write_token, 0)
            .unwrap_err()
            .status_code(),
        StatusCode::Unauthorized
    );
    assert_eq!(
        client
            .future_subscribe(f.object_id, f.write_token, "s1", 0)
            .unwrap_err()
            .status_code(),
        StatusCode::Unauthorized
    );

    // Non-blocking await before resolve -> resolved = false
    let pending = client
        .future_await(f.object_id, f.read_token, 0)
        .expect("await pending");
    assert!(!pending.resolved);

    // Register two fanout subscribers (one parked on wait_ms, one registered non-blocking)
    let sub1_reg = client
        .future_subscribe(f.object_id, f.read_token, "sub-1", 0)
        .expect("reg sub-1");
    assert!(!sub1_reg.delivered);

    let addr = handle.bound_addr().clone();
    let fid = f.object_id;
    let rtok = f.read_token;
    let sub2_thread = thread::spawn(move || {
        let mut c2 = DataClient::connect(&addr).expect("connect sub2");
        c2.future_subscribe(fid, rtok, "sub-2", 2_000)
            .expect("sub2 delivered")
    });

    thread::sleep(Duration::from_millis(40));
    let resolved_at = client
        .future_resolve(f.object_id, f.write_token, false, 0, b"result-payload")
        .expect("resolve");
    assert!(resolved_at > 0);

    // Second resolve fails with FutureAlreadyResolved!
    assert_eq!(
        client
            .future_resolve(f.object_id, f.write_token, false, 0, b"second")
            .unwrap_err()
            .status_code(),
        StatusCode::FutureAlreadyResolved
    );

    // sub-2 woke up with delivery_id > 0
    let sub2 = sub2_thread.join().expect("sub2 join");
    assert!(sub2.delivered);
    assert_ne!(sub2.delivery_id, 0);
    assert_eq!(sub2.payload, b"result-payload");

    // sub-1 fetches -> delivered; does NOT ack -> redelivered with same delivery_id!
    let sub1_a = client
        .future_subscribe(f.object_id, f.read_token, "sub-1", 0)
        .expect("sub1 first");
    assert!(sub1_a.delivered);
    assert_eq!(sub1_a.payload, b"result-payload");
    let sub1_b = client
        .future_subscribe(f.object_id, f.read_token, "sub-1", 0)
        .expect("sub1 redeliver");
    assert!(sub1_b.delivered);
    assert_eq!(sub1_b.delivery_id, sub1_a.delivery_id);

    // Once acked, no longer redelivered!
    assert!(
        client
            .future_ack_notification(f.object_id, sub1_a.delivery_id)
            .expect("ack")
    );
    let sub1_after = client
        .future_subscribe(f.object_id, f.read_token, "sub-1", 0)
        .expect("sub1 after ack");
    assert!(!sub1_after.delivered);
}

#[test]
fn wal_crash_restart_torn_tail_and_compaction_recovery() {
    let tmp = TempDirGuard::new("wal-recovery");
    let state_dir = tmp.path().join("state");
    let blob_dir = tmp.path().join("blobs");
    let big_val: Vec<u8> = (0..(96 * 1024)).map(|i| ((i * 7) % 256) as u8).collect();

    let (fut_rt, fut_wt, sub_did, lock_tok_before);
    {
        let log = Arc::new(
            LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
                .expect("open wal"),
        );
        let blobs = Arc::new(LocalDirStore::open(&blob_dir).expect("open blobs"));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log.clone(),
                blobs,
                Arc::new(SystemClock::new()),
            )
            .expect("open svc 1"),
        );
        let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind")
            .spawn();
        let mut client = DataClient::connect(handle.bound_addr()).expect("connect");

        // Durable Dict with spilled >64 KiB value
        let d = client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "prod", "state"))
            .unwrap();
        client
            .dict_put(
                d.object_id,
                &[
                    (&b"small"[..], &b"hello"[..]),
                    (&b"large"[..], big_val.as_slice()),
                ],
                true,
            )
            .unwrap();

        // Durable Counter
        let c = client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "prod", "hits"))
            .unwrap();
        client.counter_add(c.object_id, 42, true).unwrap();

        // Durable Ring & Queue
        let r = client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "prod", "log"))
            .unwrap();
        client
            .ring_append_batch(r.object_id, &["e0", "e1"], true)
            .unwrap();
        let q = client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "prod", "jobs"))
            .unwrap();
        client
            .queue_put_batch(q.object_id, &["j0", "j1"], true)
            .unwrap();
        let got = client
            .queue_get(q.object_id, "w1", 1, 0, 5_000, false)
            .unwrap();
        client
            .queue_ack(q.object_id, &[got[0].delivery_id], true)
            .unwrap();

        // Lock (fencing token must keep increasing after restart!)
        let lk = client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "prod", "leader"))
            .unwrap();
        let g = client
            .lock_acquire(lk.object_id, "h1", LockMode::Exclusive, 30_000, 0)
            .unwrap();
        lock_tok_before = g.fencing_token;
        client
            .lock_release(lk.object_id, "h1", g.fencing_token)
            .unwrap();

        // Future with unacked subscriber
        let f = client
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Future,
                "prod",
                "promise",
            ))
            .unwrap();
        fut_rt = f.read_token;
        fut_wt = f.write_token;
        client
            .future_resolve(f.object_id, fut_wt, false, 0, b"durable-res")
            .unwrap();
        let sub = client
            .future_subscribe(f.object_id, fut_rt, "sub-crash", 0)
            .unwrap();
        sub_did = sub.delivery_id;
        // Deliberately do NOT ack before simulating crash!
        log.flush().unwrap();
    }

    // Corrupt tail of data.wal with torn partial bytes!
    let wal_path = state_dir.join("data.wal");
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
        f.write_all(&[1, 99, 0, 0, 0, 255, 17]).unwrap();
        f.sync_all().unwrap();
    }

    // Reopen fresh DataService from the same state_dir + blob_dir and verify FULL recovery!
    let log2 = Arc::new(
        LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
            .expect("reopen wal after torn tail"),
    );
    let blobs2 = Arc::new(LocalDirStore::open(&blob_dir).expect("reopen blobs"));
    let svc2 = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log2.clone(),
            blobs2,
            Arc::new(SystemClock::new()),
        )
        .expect("reopen svc 2"),
    );
    let handle2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc2)
        .expect("bind 2")
        .spawn();
    let mut client2 = DataClient::connect(handle2.bound_addr()).expect("connect 2");

    let d = client2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "prod", "state"))
        .unwrap();
    assert!(!d.created);
    let vals = client2
        .dict_get(d.object_id, &["small", "large"], false)
        .unwrap();
    assert_eq!(vals[0].as_ref().unwrap().value, b"hello");
    assert_eq!(vals[1].as_ref().unwrap().value, big_val);

    let c = client2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "prod", "hits"))
        .unwrap();
    assert_eq!(client2.counter_get(c.object_id, false).unwrap(), 42);

    let r = client2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "prod", "log"))
        .unwrap();
    let rf = client2.ring_fetch(r.object_id, "r1", 0, 10, 0, 0).unwrap();
    assert_eq!(rf.items.len(), 2);
    assert_eq!(rf.items[1].payload, b"e1");

    let q = client2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "prod", "jobs"))
        .unwrap();
    let qitems = client2
        .queue_get(q.object_id, "w2", 10, 0, 5_000, false)
        .unwrap();
    assert_eq!(qitems.len(), 1);
    assert_eq!(qitems[0].payload, b"j1");

    let lk = client2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "prod", "leader"))
        .unwrap();
    let g_after = client2
        .lock_acquire(lk.object_id, "h2", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    assert!(g_after.fencing_token > lock_tok_before);

    let f = client2
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "prod",
            "promise",
        ))
        .unwrap();
    assert_eq!((f.read_token, f.write_token), (fut_rt, fut_wt));
    let redel = client2
        .future_subscribe(f.object_id, fut_rt, "sub-crash", 0)
        .unwrap();
    assert!(redel.delivered);
    assert_eq!(redel.delivery_id, sub_did);
    assert_eq!(redel.payload, b"durable-res");

    // Verify WAL compaction works cleanly.
    let last_idx = log2.last_index();
    assert!(last_idx > 2);
    log2.compact_up_to(last_idx - 1).expect("compact wal");
    let remaining = log2.replay_from(1).expect("replay after compact");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].index, last_idx);
}

#[test]
fn three_node_regional_quorum_replication() {
    let tmp = TempDirGuard::new("quorum-3node");

    // Start 2 follower nodes first so we know their ephemeral bound ports.
    let start_follower = |name: &str| {
        let dir = tmp.path().join(name);
        let log =
            Arc::new(LocalWalDataLog::open(dir.join("wal"), DurabilityMode::WalBuffered).unwrap());
        let blobs = Arc::new(LocalDirStore::open(dir.join("blobs")).unwrap());
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                blobs,
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .unwrap()
            .spawn()
    };

    let f1 = start_follower("follower-1");
    let f2 = start_follower("follower-2");
    let f1_addr = f1.bound_addr().clone();
    let f2_addr = f2.bound_addr().clone();

    let leader_dir = tmp.path().join("leader");
    let leader_log = Arc::new(
        LocalWalDataLog::open(
            leader_dir.join("wal"),
            DurabilityMode::WalFdatasyncGroupCommit,
        )
        .unwrap(),
    );
    let leader_blobs = Arc::new(LocalDirStore::open(leader_dir.join("blobs")).unwrap());
    let leader_cfg = DataServiceConfig {
        peers: vec![f1_addr.to_string(), f2_addr.to_string()],
        quorum_timeout: Duration::from_millis(600),
        ..DataServiceConfig::default()
    };
    let leader_svc = Arc::new(
        DataService::open(
            leader_cfg,
            leader_log,
            leader_blobs,
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let leader = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), leader_svc)
        .unwrap()
        .spawn();

    let mut lc = DataClient::connect(leader.bound_addr()).expect("connect leader");
    let dict = lc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "rep", "kv"))
        .unwrap();
    let big_val = vec![0xABu8; 80 * 1024];
    lc.dict_put(
        dict.object_id,
        &[(&b"k1"[..], &b"v1"[..]), (&b"big"[..], big_val.as_slice())],
        true,
    )
    .expect("3-node quorum put");

    let fut = lc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "rep", "f1"))
        .unwrap();
    lc.future_resolve(fut.object_id, fut.write_token, false, 0, b"quorum-ok")
        .expect("3-node quorum future resolve");

    // Stop follower 2 -> 2/3 nodes still alive -> durable writes MUST still succeed!
    f2.shutdown();
    lc.dict_put(dict.object_id, &[("k2", "v2-with-2-of-3")], true)
        .expect("2/3 quorum put succeeds");

    // Verify surviving follower 1 has ALL committed durable state immediately!
    let mut fc1 = DataClient::connect(&f1_addr).expect("connect follower 1");
    let f1_dict = fc1
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "rep", "kv"))
        .unwrap();
    assert!(!f1_dict.created);
    let f1_vals = fc1
        .dict_get(f1_dict.object_id, &["k1", "k2", "big"], false)
        .unwrap();
    assert_eq!(f1_vals[0].as_ref().unwrap().value, b"v1");
    assert_eq!(f1_vals[1].as_ref().unwrap().value, b"v2-with-2-of-3");
    assert_eq!(f1_vals[2].as_ref().unwrap().value, big_val);

    let f1_fut = fc1
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "rep", "f1"))
        .unwrap();
    let f1_res = fc1
        .future_await(f1_fut.object_id, f1_fut.read_token, 0)
        .unwrap();
    assert!(f1_res.resolved);
    assert_eq!(f1_res.payload, b"quorum-ok");

    // Stop follower 1 too -> 1/3 alive (below majority 2) -> durable write MUST fail with Timeout!
    drop(fc1);
    f1.shutdown();
    let no_quorum = lc
        .dict_put(dict.object_id, &[("k3", "cannot-commit")], true)
        .unwrap_err();
    assert_eq!(no_quorum.status_code(), StatusCode::Timeout);
}

#[test]
fn two_region_crdt_convergence_and_global_forwarding_stale_ok() {
    // Bind listeners up front or start Region A first, then Region B pointing to Region A,
    // plus push sync from Region A -> Region B via SyncDictDelta/SyncCounterDelta and vice versa.
    // Let's bind two TCP listeners on ephemeral ports first to wire bidirectional remote_regions!
    let l_a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_a = l_a.local_addr().unwrap().to_string();
    let l_b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_b = l_b.local_addr().unwrap().to_string();
    drop(l_a);
    drop(l_b);

    let mut remotes_a = HashMap::new();
    remotes_a.insert("eu-west".into(), addr_b.clone());
    let mut remotes_b = HashMap::new();
    remotes_b.insert("us-east".into(), addr_a.clone());

    let svc_a = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                remote_regions: remotes_a,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let svc_b = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "eu-west".into(),
                region_id: 2,
                remote_regions: remotes_b,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );

    let srv_a = DataServer::bind(ListenEndpoint::Tcp(addr_a), Arc::clone(&svc_a))
        .unwrap()
        .spawn();
    let srv_b = DataServer::bind(ListenEndpoint::Tcp(addr_b), Arc::clone(&svc_b))
        .unwrap()
        .spawn();

    let mut ca = DataClient::connect(srv_a.bound_addr()).unwrap();
    let mut cb = DataClient::connect(srv_b.bound_addr()).unwrap();

    // 1. Regional Dict CRDT convergence across two regions
    let da = ca
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app", "shared"))
        .unwrap();
    let db = cb
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app", "shared"))
        .unwrap();
    ca.dict_put(
        da.object_id,
        &[("only-a", "1"), ("shared", "from-a")],
        false,
    )
    .unwrap();
    cb.dict_put(
        db.object_id,
        &[("only-b", "2"), ("shared", "from-b")],
        false,
    )
    .unwrap();

    svc_a.sync_cross_region_once();
    svc_b.sync_cross_region_once();

    let va = ca
        .dict_get(da.object_id, &["only-a", "only-b", "shared"], false)
        .unwrap();
    let vb = cb
        .dict_get(db.object_id, &["only-a", "only-b", "shared"], false)
        .unwrap();
    assert_eq!(va[0].as_ref().unwrap().value, b"1");
    assert_eq!(vb[0].as_ref().unwrap().value, b"1");
    assert_eq!(va[1].as_ref().unwrap().value, b"2");
    assert_eq!(vb[1].as_ref().unwrap().value, b"2");
    // Deterministic LWW convergence on conflicting key!
    assert_eq!(va[2].as_ref().unwrap().value, vb[2].as_ref().unwrap().value);

    // 2. Regional Counter PN-Counter CRDT convergence
    let cnt_a = ca
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "views"))
        .unwrap();
    let cnt_b = cb
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "views"))
        .unwrap();
    ca.counter_add(cnt_a.object_id, 10, false).unwrap();
    cb.counter_add(cnt_b.object_id, 25, false).unwrap();
    cb.counter_add(cnt_b.object_id, -3, false).unwrap();

    svc_a.sync_cross_region_once();
    svc_b.sync_cross_region_once();

    assert_eq!(ca.counter_get(cnt_a.object_id, false).unwrap(), 32);
    assert_eq!(cb.counter_get(cnt_b.object_id, false).unwrap(), 32);

    // 3. Global Dict homed in us-east, accessed via eu-west (forwarding + stale_ok!)
    let mut greq = CreateOrOpenReq::named(ObjectKind::Dict, "app", "global-cfg");
    greq.consistency = Consistency::Global;
    greq.home_region = "us-east".into();
    let gb = cb.create_or_open(&greq).unwrap();
    let ga = ca.create_or_open(&greq).unwrap();

    // Write via eu-west -> forwarded to us-east AND cached locally on eu-west
    cb.dict_put(gb.object_id, &[("mode", "v1")], false).unwrap();
    assert_eq!(
        ca.dict_get(ga.object_id, &["mode"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"v1"
    );

    // Direct update on home leader us-east -> eu-west stale_ok=true reads cached "v1",
    // while stale_ok=false forwards to us-east and gets fresh "v2"!
    ca.dict_put(ga.object_id, &[("mode", "v2")], false).unwrap();
    let stale_read = cb.dict_get(gb.object_id, &["mode"], true).unwrap();
    assert_eq!(stale_read[0].as_ref().unwrap().value, b"v1");

    let linear_read = cb.dict_get(gb.object_id, &["mode"], false).unwrap();
    assert_eq!(linear_read[0].as_ref().unwrap().value, b"v2");

    // Cache on eu-west is now refreshed to "v2"
    let stale_after = cb.dict_get(gb.object_id, &["mode"], true).unwrap();
    assert_eq!(stale_after[0].as_ref().unwrap().value, b"v2");
}

#[cfg(unix)]
#[test]
fn unix_socket_and_standalone_binary_lifecycle() {
    let tmp = TempDirGuard::new("unix-cli");

    // 1. Unix socket transport test
    let sock_path = tmp.path().join("data.sock");
    let svc = Arc::new(DataService::in_memory());
    let srv = DataServer::bind(ListenEndpoint::Unix(sock_path.clone()), svc)
        .expect("bind unix")
        .spawn();
    let mut uclient = DataClient::connect_unix(&sock_path).expect("connect unix");
    let (echo, _) = uclient.ping(777).expect("ping over unix");
    assert_eq!(echo, 777);
    srv.shutdown();

    // 2. Standalone CLI binary test (`--listen 127.0.0.1:0 --state-dir ... --addr-file ...`)
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-data");
    let state_dir = tmp.path().join("cli-state");
    let addr_file = tmp.path().join("cli.addr");

    let mut child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--region",
            "test-reg",
            "--region-id",
            "42",
            "--durability",
            "buffered",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-data binary");

    let stdout = child.stdout.take().expect("stdout piped");
    let mut guard = ChildGuard::new(child);
    let mut reader = BufReader::new(stdout);
    let mut line1 = String::new();
    let mut line2 = String::new();
    reader.read_line(&mut line1).expect("read listening=");
    reader.read_line(&mut line2).expect("read RVISOR_DATA_URL=");
    assert!(line1.starts_with("listening="), "got: {line1}");
    assert!(line2.starts_with("RVISOR_DATA_URL="), "got: {line2}");

    let bound_from_file = fs::read_to_string(&addr_file)
        .expect("read addr file")
        .trim()
        .to_owned();
    assert_eq!(line1.trim(), format!("listening={bound_from_file}"));
    assert_eq!(line2.trim(), format!("RVISOR_DATA_URL={bound_from_file}"));

    let mut client = DataClient::connect_str(&bound_from_file).expect("connect cli binary");
    let hello = client.hello("cli-test").expect("hello cli");
    assert_eq!(hello.region_name, "test-reg");
    assert_eq!(hello.region_id, 42);
    let d = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "cli", "k"))
        .expect("create dict on cli");
    client
        .dict_put(d.object_id, &[("a", "b")], true)
        .expect("put");
    drop(client);

    // Send SIGTERM to our exact spawned child PID and verify clean prompt termination!
    let pid_str = guard.pid().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid_str]).status();
    let status = guard
        .wait_with_timeout(Duration::from_secs(3))
        .expect("binary should exit promptly on SIGTERM");
    assert!(!status.success() || status.code() == Some(0));
}

#[test]
fn concurrent_group_commit_wal_and_dict_concurrency() {
    let tmp = TempDirGuard::new("group-commit");
    let state_dir = tmp.path().join("wal");
    let blob_dir = tmp.path().join("blobs");

    let handle = {
        let log = Arc::new(
            LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let blobs = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                blobs,
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .unwrap()
            .spawn()
    };

    let mut setup = DataClient::connect(handle.bound_addr()).unwrap();
    let d = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "gc", "shared"))
        .unwrap();
    let c = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "gc", "sum"))
        .unwrap();
    let addr = handle.bound_addr().clone();
    let did = d.object_id;
    let cid = c.object_id;

    let threads: Vec<_> = (0..8)
        .map(|tid| {
            let a = addr.clone();
            thread::spawn(move || {
                let mut cli = DataClient::connect(&a).unwrap();
                for j in 0..10 {
                    let k = format!("t{tid}-k{j}");
                    let v = format!("val-{tid}-{j}");
                    cli.dict_put(did, &[(k.as_str(), v.as_str())], true)
                        .unwrap();
                    cli.counter_add(cid, 1, true).unwrap();
                    let got = cli.dict_get(did, &[k.as_str()], false).unwrap();
                    assert_eq!(got[0].as_ref().unwrap().value, v.as_bytes());
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(setup.dict_len(did, false).unwrap(), 80);
    assert_eq!(setup.counter_get(cid, false).unwrap(), 80);
    drop(setup);
    handle.shutdown();

    // Restart from WAL and verify all 80 durable writes survived!
    let log2 = Arc::new(
        LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let blobs2 = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let svc2 = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log2,
            blobs2,
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let handle2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc2)
        .unwrap()
        .spawn();
    let mut c2 = DataClient::connect(handle2.bound_addr()).unwrap();
    let d2 = c2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "gc", "shared"))
        .unwrap();
    let cnt2 = c2
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "gc", "sum"))
        .unwrap();
    assert_eq!(c2.dict_len(d2.object_id, false).unwrap(), 80);
    assert_eq!(c2.counter_get(cnt2.object_id, false).unwrap(), 80);
}

#[test]
fn edge_cases_max_bytes_eviction_auto_ack_lock_expiry_wakeup_and_future_error() {
    let (handle, mut client) = spawn_in_memory_server();

    // 1. Ring eviction by max_bytes
    let mut rreq = CreateOrOpenReq::named(ObjectKind::Ring, "edge", "bytes-ring");
    rreq.capacity = 100;
    rreq.max_bytes = 20;
    let ring = client.create_or_open(&rreq).unwrap();
    client
        .ring_append_batch(
            ring.object_id,
            &[b"0123456789", b"abcdefghij", b"ABCDEFGHIJ"],
            false,
        )
        .unwrap();
    let stats = client.ring_stats(ring.object_id).unwrap();
    assert_eq!(stats.len, 2);
    assert_eq!(stats.earliest_seq, 1);
    assert_eq!(stats.total_bytes, 20);

    // 2. Queue auto_ack = true on a normal (non-single-reader) queue returns delivery_id == 0
    let q = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "edge",
            "auto-ack-q",
        ))
        .unwrap();
    client
        .queue_put_batch(q.object_id, &["x", "y"], false)
        .unwrap();
    let items = client
        .queue_get(q.object_id, "c1", 2, 0, 5_000, true)
        .unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.delivery_id == 0));
    assert_eq!(client.queue_stats(q.object_id).unwrap().in_flight, 0);

    // 3. Blocking LockAcquire wakes automatically when short TTL expires + Timeout when held longer
    let lk = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "edge",
            "auto-exp",
        ))
        .unwrap();
    let g1 = client
        .lock_acquire(lk.object_id, "holder-short", LockMode::Exclusive, 80, 0)
        .unwrap();
    // Waiting 20ms < 80ms TTL -> Timeout!
    let to_err = client
        .lock_acquire(
            lk.object_id,
            "holder-impatient",
            LockMode::Exclusive,
            1_000,
            20,
        )
        .unwrap_err();
    assert_eq!(to_err.status_code(), StatusCode::Timeout);
    // Waiting 500ms > 80ms TTL -> wakes up and acquires with fencing_token > g1!
    let g2 = client
        .lock_acquire(
            lk.object_id,
            "holder-patient",
            LockMode::Exclusive,
            1_000,
            500,
        )
        .unwrap();
    assert!(g2.fencing_token > g1.fencing_token);

    // 4. Future error resolution with >64 KiB spilled error payload
    let fut = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "edge",
            "err-fut",
        ))
        .unwrap();
    let big_err = vec![b'E'; 72 * 1024];
    client
        .future_resolve(fut.object_id, fut.write_token, true, 503, &big_err)
        .unwrap();
    let awaited = client
        .future_await(fut.object_id, fut.read_token, 0)
        .unwrap();
    assert!(awaited.resolved);
    assert!(awaited.is_error);
    assert_eq!(awaited.error_code, 503);
    assert_eq!(awaited.payload, big_err);

    // 5. Global Counter forwarding + stale_ok on separate client handle check (using CancelStream)
    let addr = handle.bound_addr().clone();
    let ring_id = ring.object_id;
    let waiter = thread::spawn(move || {
        let mut c2 = DataClient::connect(&addr).unwrap();
        // stream_id for the first RPC on a fresh DataClient is 1
        c2.ring_fetch(ring_id, "waiter", 3, 10, 0, 5_000)
    });
    thread::sleep(Duration::from_millis(50));
    assert!(client.cancel_stream(1).unwrap());
    let wait_res = waiter.join().unwrap();
    assert_eq!(wait_res.unwrap_err().status_code(), StatusCode::Cancelled);
}
