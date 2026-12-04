#![forbid(unsafe_code)]

//! Comprehensive unit & integration tests for `rvisor-infra-data`:
//! wire framing validation, all 7 primitives, error paths, sessions/ephemeral cleanup,
//! `rvisor-blob` spilling, WAL crash/torn-tail recovery,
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

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore, MemoryStore};
use rvisor_infra_data::proto::{decode_error_payload, encode_error_payload};
use rvisor_infra_data::{
    BinWriter, Consistency, CreateOrOpenReq, DATA_FRAME_MAGIC, DATA_PROTO_VERSION,
    DEFAULT_DICT_SCAN_INDEX_IDLE_MS, DataClient, DataError, DataLog, DataServer, DataServerHandle,
    DataService, DataServiceConfig, DictDeltaEntry, DictScanEntry, DictTxWrite, DurabilityMode,
    ListenEndpoint, LocalWalDataLog, LockMode, MAX_DATA_FRAME_LEN, MAX_DICT_SCAN_LIMIT,
    MAX_DICT_SCAN_PREVIEW_BYTES, MAX_OBJECT_SCAN_EXAMINED, MAX_OBJECT_SCAN_LIMIT,
    MAX_QUEUE_PEEK_LIMIT, MAX_QUEUE_PEEK_PREVIEW_BYTES, ManualClock, OBJ_FLAG_SINGLE_READER,
    ObjectKind, ObjectScanEntry, Opcode, QueuePeekEntry, QueuePeekState, RawFrameHeader,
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
    serve_and_connect(Arc::new(DataService::in_memory()))
}

fn serve_and_connect(svc: Arc<DataService>) -> (DataServerHandle, DataClient) {
    let server =
        DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc).expect("bind test server");
    let handle = server.spawn();
    let client = DataClient::connect(handle.bound_addr()).expect("connect client");
    (handle, client)
}

fn serve_and_connect_no_reaper(svc: Arc<DataService>) -> (DataServerHandle, DataClient) {
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind test server")
        .with_reaper(false);
    let handle = server.spawn();
    let client = DataClient::connect(handle.bound_addr()).expect("connect client");
    (handle, client)
}

#[test]
fn snapshot_carries_sessions_and_their_ephemeral_objects() {
    let src = Arc::new(DataService::in_memory());
    let (_src_srv, mut c) = serve_and_connect(Arc::clone(&src));
    let (sid, _) = c.open_session(30_000, "owner").unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", sid);
    req.durable_default = true;
    let obj = c.create_or_open(&req).unwrap().object_id;
    c.counter_add(obj, 3, true).unwrap();
    let snap = src.encode_snapshot(0, Default::default()).unwrap();

    let dst = Arc::new(DataService::in_memory());
    dst.restore_snapshot(&snap).unwrap();
    let (_dst_srv, mut d) = serve_and_connect(dst);
    assert_eq!(d.counter_get(obj, false).unwrap(), 3);
    d.heartbeat_session(sid, 0).unwrap();
    let (next_sid, _) = d.open_session(30_000, "other").unwrap();
    assert!(next_sid > sid, "session ids reused after restore");
    assert_eq!(d.close_session(sid).unwrap(), 1);
    assert!(matches!(
        d.counter_get(obj, false),
        Err(DataError::NotFound(_))
    ));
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
        let t = Instant::now();
        let got = c2
            .ring_fetch(oid, "reader-a", u64::MAX, 10, 0, 30_000)
            .expect("long poll fetch");
        (got, t.elapsed())
    });
    thread::sleep(Duration::from_millis(40));
    client
        .ring_append_batch(ring.object_id, &["woke-up!"], false)
        .expect("append wake");
    let (woke, waited) = waiter.join().expect("waiter join");
    assert!(
        waited < Duration::from_secs(10),
        "append woke fetch after {waited:?}"
    );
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
    // Readers' TTLs outlast the writer's wait, so only a release can wake it.
    let s1 = client
        .lock_acquire(rw.object_id, "r1", LockMode::Shared, 60_000, 0)
        .expect("shared 1");
    let s2 = client
        .lock_acquire(rw.object_id, "r2", LockMode::Shared, 60_000, 0)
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
        let t = Instant::now();
        let got = c2
            .lock_acquire(rw_id, "w1", LockMode::Exclusive, 5_000, 30_000)
            .expect("writer acquired");
        (got, t.elapsed())
    });
    thread::sleep(Duration::from_millis(30));
    client
        .lock_release(rw.object_id, "r1", s1.fencing_token)
        .unwrap();
    client
        .lock_release(rw.object_id, "r2", s2.fencing_token)
        .unwrap();
    let (w_grant, waited) = writer.join().expect("writer join");
    assert!(
        waited < Duration::from_secs(10),
        "release woke writer after {waited:?}"
    );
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
        let t = Instant::now();
        let got = c2
            .future_subscribe(fid, rtok, "sub-2", 30_000)
            .expect("sub2 delivered");
        (got, t.elapsed())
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
    let (sub2, waited) = sub2_thread.join().expect("sub2 join");
    assert!(
        waited < Duration::from_secs(10),
        "resolve woke sub-2 after {waited:?}"
    );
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
fn two_region_crdt_convergence_and_global_forwarding_stale_ok() {
    // Use Unix domain sockets inside a fresh TempDirGuard to wire bidirectional remote_regions
    // with ZERO TCP port drop-and-rebind TOCTOU race!
    let tmp = TempDirGuard::new("two-region");
    let sock_a = tmp.path().join("region-a.sock");
    let sock_b = tmp.path().join("region-b.sock");
    let addr_a = format!("unix://{}", sock_a.display());
    let addr_b = format!("unix://{}", sock_b.display());

    let mut remotes_a = HashMap::new();
    remotes_a.insert("eu-west".into(), addr_b);
    let mut remotes_b = HashMap::new();
    remotes_b.insert("us-east".into(), addr_a);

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

    let srv_a = DataServer::bind(ListenEndpoint::Unix(sock_a), Arc::clone(&svc_a))
        .unwrap()
        .spawn();
    let srv_b = DataServer::bind(ListenEndpoint::Unix(sock_b), Arc::clone(&svc_b))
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

    // Send SIGTERM to our exact spawned child PID and verify a clean exit + post-SIGTERM WAL
    // recovery!
    let pid_str = guard.pid().to_string();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid_str])
        .status()
        .expect("invoke kill -TERM");
    assert!(kill_status.success());
    let status = guard
        .wait_with_timeout(Duration::from_secs(30))
        .expect("binary should exit promptly on SIGTERM");
    assert_eq!(status.code(), Some(0), "SIGTERM is a clean stop");

    // Reopen WAL + blobs from the same state_dir and verify durable write survived SIGTERM!
    let log_after = Arc::new(
        LocalWalDataLog::open(&state_dir, DurabilityMode::WalBuffered)
            .expect("reopen WAL after SIGTERM"),
    );
    let blobs_after =
        Arc::new(LocalDirStore::open(state_dir.join("blobs")).expect("reopen blobs after SIGTERM"));
    let svc_after = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log_after,
            blobs_after,
            Arc::new(SystemClock::new()),
        )
        .expect("reopen service after SIGTERM"),
    );
    let srv_after = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc_after)
        .expect("bind recovery server")
        .spawn();
    let mut c_after = DataClient::connect(srv_after.bound_addr()).expect("connect recovery");
    let d_after = c_after
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "cli", "k"))
        .expect("reopen dict after SIGTERM");
    assert!(!d_after.created);
    let got_after = c_after
        .dict_get(d_after.object_id, &["a"], false)
        .expect("get after SIGTERM");
    assert_eq!(got_after[0].as_ref().unwrap().value, b"b");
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

    // 3. Blocking LockAcquire wakes automatically when short TTL expires + LockContended when held longer
    let lk = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "edge",
            "auto-exp",
        ))
        .unwrap();
    let g0 = client
        .lock_acquire(lk.object_id, "holder-long", LockMode::Exclusive, 600_000, 0)
        .unwrap();
    // Waiting 20ms < TTL -> LockContended (non-ambiguous, not applied)!
    let to_err = client
        .lock_acquire(
            lk.object_id,
            "holder-impatient",
            LockMode::Exclusive,
            1_000,
            20,
        )
        .unwrap_err();
    assert_eq!(to_err.status_code(), StatusCode::LockContended);
    assert!(!to_err.outcome_unknown());
    client
        .lock_release(lk.object_id, "holder-long", g0.fencing_token)
        .unwrap();
    let g1 = client
        .lock_acquire(lk.object_id, "holder-short", LockMode::Exclusive, 80, 0)
        .unwrap();
    // Waiting far longer than the 80ms TTL -> wakes up and acquires with fencing_token > g1!
    let t_patient = Instant::now();
    let g2 = client
        .lock_acquire(
            lk.object_id,
            "holder-patient",
            LockMode::Exclusive,
            1_000,
            30_000,
        )
        .unwrap();
    let waited = t_patient.elapsed();
    assert!(
        waited < Duration::from_secs(10),
        "TTL expiry woke acquire after {waited:?}"
    );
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

    // 5. Cross-connection stream isolation: client 1 calling cancel_stream(1) MUST NOT cancel
    // client 2's in-flight stream_id = 1!
    let addr = handle.bound_addr().clone();
    let ring_id = ring.object_id;
    let waiter = thread::spawn(move || {
        let mut c2 = DataClient::connect(&addr).unwrap();
        let t = Instant::now();
        let got = c2.ring_fetch(ring_id, "waiter", 3, 10, 0, 30_000);
        (got, t.elapsed())
    });
    let registered_by = Instant::now() + Duration::from_secs(30);
    while handle.service().inflight_streams_with_id(1) == 0 {
        assert!(Instant::now() < registered_by, "waiter never parked");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!client.cancel_stream(1).unwrap());
    // Now wake waiter via append -> receives item cleanly!
    client
        .ring_append_batch(ring_id, &["after-non-cancel"], false)
        .unwrap();
    let (wait_res, waited) = waiter.join().unwrap();
    let wait_res = wait_res.unwrap();
    assert!(
        waited < Duration::from_secs(10),
        "append woke fetch after {waited:?}"
    );
    assert_eq!(wait_res.items.len(), 1);
    assert_eq!(wait_res.items[0].payload, b"after-non-cancel");
}

// ===========================================================================
// Critic Review Regression Tests (B1–B6, M1–M7, and Minor Findings)
// ===========================================================================

#[test]
fn b1_pipelined_partial_next_frame_and_blocking_op_do_not_stall() {
    use rvisor_infra_data::{BinReader, FrameHeader};

    let (handle, mut client) = spawn_in_memory_server();
    client
        .set_timeouts(Some(Duration::from_secs(20)), Some(Duration::from_secs(20)))
        .unwrap();

    // Build complete Request 1 (Ping nonce=111) + Request 2 (Ping nonce=222).
    let mut req1 = Vec::new();
    req1.extend_from_slice(&FrameHeader::request(Opcode::Ping, 0, 10, 8).encode());
    req1.extend_from_slice(&111u64.to_le_bytes());

    let mut req2 = Vec::new();
    req2.extend_from_slice(&FrameHeader::request(Opcode::Ping, 0, 11, 8).encode());
    req2.extend_from_slice(&222u64.to_le_bytes());

    // Send Request 1 + ONLY 5 partial bytes of Request 2 in one single write!
    let mut combined = req1.clone();
    combined.extend_from_slice(&req2[..5]);
    client.write_raw_bytes(&combined).unwrap();

    // Response 1 MUST arrive immediately without waiting for the rest of Request 2!
    let t0 = Instant::now();
    let (hdr1, body1) = client.recv_raw().expect("response 1 must not stall");
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "response 1 stalled on partial next frame: {:?}",
        t0.elapsed()
    );
    assert_eq!(hdr1.stream_id, 10);
    let mut r1 = BinReader::new(&body1);
    assert_eq!(r1.read_u64().unwrap(), 111);
    let _ = r1.read_u64().unwrap();
    r1.finish().unwrap();

    // Now send remaining bytes of Request 2 -> Response 2 MUST arrive cleanly!
    client.write_raw_bytes(&req2[5..]).unwrap();
    let (hdr2, body2) = client.recv_raw().expect("response 2");
    assert_eq!(hdr2.stream_id, 11);
    let mut r2 = BinReader::new(&body2);
    assert_eq!(r2.read_u64().unwrap(), 222);
    let _ = r2.read_u64().unwrap();
    r2.finish().unwrap();

    // Also verify Request 1 (Ping) + complete blocking Request 2 (RingFetch wait_ms=30000) sent
    // together flushes Response 1 BEFORE parking on RingFetch!
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "b1", "wait"))
        .unwrap();
    let mut fetch_body = BinWriter::new();
    fetch_body.write_u64(ring.object_id);
    fetch_body.write_str("r1");
    fetch_body.write_u64(0);
    fetch_body.write_u32(10);
    fetch_body.write_u32(0);
    fetch_body.write_u32(30_000);

    let mut burst = Vec::new();
    burst.extend_from_slice(&FrameHeader::request(Opcode::Ping, 0, 20, 8).encode());
    burst.extend_from_slice(&333u64.to_le_bytes());
    burst.extend_from_slice(
        &FrameHeader::request(Opcode::RingFetch, 0, 21, fetch_body.len() as u32).encode(),
    );
    burst.extend_from_slice(fetch_body.as_slice());
    client.write_raw_bytes(&burst).unwrap();

    let t1 = Instant::now();
    let (ping_hdr, ping_body) = client
        .recv_raw()
        .expect("ping before blocking fetch must arrive immediately");
    assert!(
        t1.elapsed() < Duration::from_secs(10),
        "ping stalled behind blocking RingFetch: {:?}",
        t1.elapsed()
    );
    assert_eq!(ping_hdr.stream_id, 20);
    let mut pr = BinReader::new(&ping_body);
    assert_eq!(pr.read_u64().unwrap(), 333);

    // Unblock the parked RingFetch from a second connection.
    let mut waker = DataClient::connect(handle.bound_addr()).unwrap();
    waker
        .ring_append_batch(ring.object_id, &[b"wake"], false)
        .unwrap();
    let (fetch_hdr, _) = client.recv_raw().expect("ring fetch woke");
    assert_eq!(fetch_hdr.stream_id, 21);
}

#[test]
fn b2_response_amplification_oom_and_frame_size_bounds() {
    use rvisor_infra_data::MAX_SINGLE_ITEM_PAYLOAD_LEN;

    let (_handle, mut client) = spawn_in_memory_server();

    // 1. Repeated-key DictGet amplification: 1 MiB value requested 20 times (~300 B request ->
    // >20 MiB response) MUST fail cleanly with InvalidFrame WITHOUT OOMing or dropping the socket!
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "b2", "amp"))
        .unwrap();
    let big_val = vec![0x5Au8; 1024 * 1024]; // 1 MiB
    client
        .dict_put(dict.object_id, &[(&b"k"[..], big_val.as_slice())], false)
        .unwrap();
    let repeated_keys: Vec<&[u8]> = vec![&b"k"[..]; 20];
    let err = client
        .dict_get(dict.object_id, &repeated_keys, false)
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::InvalidFrame);

    // Connection MUST stay framed and usable after the rejected amplification request!
    assert_eq!(client.ping(9001).unwrap().0, 9001);

    // 2. DictKeys frame-size truncation: store 90 keys of 200 KiB each (~18 MiB total > 16 MiB)
    // and verify DictKeys paginates with done == false and valid next_cursor!
    let kdict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "b2", "keys-cap"))
        .unwrap();
    for i in 0..90u32 {
        let mut key = vec![b'a'; 200 * 1024];
        key[0..4].copy_from_slice(&i.to_be_bytes());
        client
            .dict_put(kdict.object_id, &[(key.as_slice(), &b"v"[..])], false)
            .unwrap();
    }
    let p1 = client
        .dict_keys(kdict.object_id, b"", 0, 200, false)
        .unwrap();
    assert!(
        !p1.done,
        "DictKeys should truncate page to fit MAX_DATA_FRAME_LEN"
    );
    assert_eq!(p1.total_len, 90);
    assert!(p1.keys.len() < 90 && !p1.keys.is_empty());
    assert_eq!(p1.next_cursor, p1.keys.len() as u64);

    let p2 = client
        .dict_keys(kdict.object_id, b"", p1.next_cursor, 200, false)
        .unwrap();
    assert!(p2.done);
    assert_eq!(p1.keys.len() + p2.keys.len(), 90);

    // 3. Single-item payload cap on RingAppend and QueuePut (> MAX_DATA_FRAME_LEN - 64 rejected!).
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "b2", "cap-ring"))
        .unwrap();
    let queue = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "b2", "cap-q"))
        .unwrap();
    let too_big = vec![0x77u8; MAX_SINGLE_ITEM_PAYLOAD_LEN + 1];
    assert_eq!(
        client
            .ring_append_batch(ring.object_id, &[too_big.as_slice()], false)
            .unwrap_err()
            .status_code(),
        StatusCode::InvalidArgument
    );
    assert_eq!(
        client
            .queue_put_batch(queue.object_id, &[too_big.as_slice()], false)
            .unwrap_err()
            .status_code(),
        StatusCode::InvalidArgument
    );
    // Boundary item of exact MAX_SINGLE_ITEM_PAYLOAD_LEN is accepted AND fetchable!
    let max_ok = vec![0x33u8; MAX_SINGLE_ITEM_PAYLOAD_LEN];
    client
        .ring_append_batch(ring.object_id, &[max_ok.as_slice()], false)
        .unwrap();
    let rf = client
        .ring_fetch(ring.object_id, "r", 0, 1, MAX_DATA_FRAME_LEN, 0)
        .unwrap();
    assert_eq!(rf.items.len(), 1);
    assert_eq!(rf.items[0].payload.len(), MAX_SINGLE_ITEM_PAYLOAD_LEN);

    client
        .queue_put_batch(queue.object_id, &[max_ok.as_slice()], false)
        .unwrap();
    let qg = client
        .queue_get(queue.object_id, "c", 1, 0, 5_000, true)
        .unwrap();
    assert_eq!(qg.len(), 1);
    assert_eq!(qg[0].payload.len(), MAX_SINGLE_ITEM_PAYLOAD_LEN);
}

#[test]
fn b3_wal_concurrent_compaction_term_durability_and_corrupt_tail_guard() {
    use rvisor_protocol::LeaderTerm;

    // 1. Concurrent append() + compact_up_to() MUST NOT lose a single entry to an unlinked WAL!
    let tmp = TempDirGuard::new("b3-wal-compact");
    let wal_dir = tmp.path().join("wal");
    let log =
        Arc::new(LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap());

    let writers: Vec<_> = (0..4usize)
        .map(|tid| {
            let l = Arc::clone(&log);
            thread::spawn(move || {
                let mut my_indices = Vec::new();
                for i in 0..40u32 {
                    let payload = format!("t{tid}-m{i}").into_bytes();
                    let idx = l.append(&payload).expect("concurrent append");
                    my_indices.push((idx, payload));
                }
                my_indices
            })
        })
        .collect();

    // Concurrently compact while writers are appending!
    let mut max_compacted = 0u64;
    for _ in 0..20 {
        let last = log.last_index();
        if last > max_compacted + 5 {
            let target = last - 5;
            log.compact_up_to(target).expect("concurrent compact_up_to");
            max_compacted = target;
        }
        thread::sleep(Duration::from_millis(2));
    }

    let mut all_written: HashMap<u64, Vec<u8>> = HashMap::new();
    for w in writers {
        for (idx, payload) in w.join().unwrap() {
            all_written.insert(idx, payload);
        }
    }
    assert_eq!(all_written.len(), 160);
    let final_last = log.last_index();
    assert_eq!(final_last, 160);
    drop(log);

    // Reopen fresh WAL from disk and assert EVERY uncompacted entry survived intact!
    let reopened =
        LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    assert_eq!(reopened.last_index(), final_last);
    let recovered = reopened.replay_from(1).unwrap();
    let expected_remaining = (final_last - max_compacted) as usize;
    assert_eq!(recovered.len(), expected_remaining);
    for entry in recovered {
        assert_eq!(all_written.get(&entry.index), Some(&entry.payload));
    }

    // 2. advance_leader_term durability WITHOUT calling flush()!
    let tmp_term = TempDirGuard::new("b3-term");
    let log_t =
        LocalWalDataLog::open(tmp_term.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    assert_eq!(
        log_t.advance_leader_term(LeaderTerm(42)).unwrap(),
        LeaderTerm(42)
    );
    // Open a second handle immediately WITHOUT dropping/flushing `log_t` first!
    let log_t2 =
        LocalWalDataLog::open(tmp_term.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    assert_eq!(log_t2.leader_term(), LeaderTerm(42));
    drop(log_t2);
    drop(log_t);

    // 3. Corrupt-tail oversized payload_len (claims 15 MiB when file is tiny) MUST NOT OOM and
    // MUST recover all prior valid records!
    let tmp_corrupt = TempDirGuard::new("b3-corrupt-tail");
    {
        let l = LocalWalDataLog::open(tmp_corrupt.path(), DurabilityMode::WalFdatasyncGroupCommit)
            .unwrap();
        l.append(b"good-1").unwrap();
        l.append(b"good-2").unwrap();
    }
    let wal_file = tmp_corrupt.path().join("data.wal");
    {
        let mut f = OpenOptions::new().append(true).open(&wal_file).unwrap();
        let mut bad_hdr = [0u8; 25];
        bad_hdr[0] = 1; // REC_KIND_ENTRY
        bad_hdr[1..9].copy_from_slice(&3u64.to_le_bytes());
        bad_hdr[9..17].copy_from_slice(&1u64.to_le_bytes());
        // Huge payload_len (15 MiB) with only 4 trailing bytes!
        bad_hdr[17..21].copy_from_slice(&(15u32 * 1024 * 1024).to_le_bytes());
        bad_hdr[21..25].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        f.write_all(&bad_hdr).unwrap();
        f.write_all(&[1, 2, 3, 4]).unwrap();
        f.sync_all().unwrap();
    }
    let recovered_log =
        LocalWalDataLog::open(tmp_corrupt.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    let entries = recovered_log.replay_from(1).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].payload, b"good-1");
    assert_eq!(entries[1].payload, b"good-2");
}

#[test]
fn b4_wal_before_mutate_catalog_rollback_and_queue_first_seq_replay() {
    use rvisor_infra_data::DataLogEntry;
    use rvisor_protocol::LeaderTerm;
    use std::sync::atomic::AtomicBool;

    struct ToggleFailLog {
        inner: LocalWalDataLog,
        fail_writes: AtomicBool,
    }

    impl DataLog for ToggleFailLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected WAL failure".into()));
            }
            self.inner.append(payload)
        }
        fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected WAL failure".into()));
            }
            self.inner.append_enqueue(payload)
        }
        fn wait_synced(&self, tok: u64) -> Result<(), DataError> {
            self.inner.wait_synced(tok)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected WAL failure".into()));
            }
            self.inner.append_batch(payloads)
        }
        fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
            self.inner.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.inner.leader_term()
        }
        fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.inner.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.inner.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.inner.flush()
        }
    }

    let log = Arc::new(ToggleFailLog {
        inner: LocalWalDataLog::in_memory(),
        fail_writes: AtomicBool::new(false),
    });
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log.clone(),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();

    // Create objects while WAL is healthy.
    let fut = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "b4", "fut"))
        .unwrap();
    let lk = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "b4", "lk"))
        .unwrap();
    let dict = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "b4", "d"))
        .unwrap();
    c.dict_put(dict.object_id, &[("k", "v0")], true).unwrap();
    let cnt = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "b4", "c"))
        .unwrap();
    let mut q_req = CreateOrOpenReq::named(ObjectKind::Queue, "b4", "q");
    q_req.obj_flags = OBJ_FLAG_SINGLE_READER;
    let q = c.create_or_open(&q_req).unwrap();
    c.queue_put_batch(q.object_id, &[b"msg0"], true).unwrap();

    // Start a parked FutureAwait waiter on another thread.
    let addr = srv.bound_addr().clone();
    let fid = fut.object_id;
    let rtok = fut.read_token;
    let waiter = thread::spawn(move || {
        let mut c2 = DataClient::connect(&addr).unwrap();
        c2.future_await(fid, rtok, 250).unwrap()
    });
    thread::sleep(Duration::from_millis(30));

    // Inject WAL failure!
    log.fail_writes.store(true, Ordering::SeqCst);

    // 1. Catalog rollback on CreateOrOpen failure.
    assert!(
        c.create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "b4",
            "rolled-back"
        ))
        .is_err()
    );
    assert!(
        c.list_objects("b4", None)
            .unwrap()
            .iter()
            .all(|o| o.name != "rolled-back"),
        "failed CreateOrOpen MUST roll back catalog insertion"
    );

    // 2. FutureResolve MUST fail WITHOUT waking waiter or resolving future!
    assert!(
        c.future_resolve(fut.object_id, fut.write_token, false, 0, b"nope")
            .is_err()
    );
    let waiter_res = waiter.join().unwrap();
    assert!(
        !waiter_res.resolved,
        "FutureAwait waiter MUST NOT be woken when WAL commit fails"
    );

    // 3. LockAcquire MUST fail WITHOUT mutating grants or burning fencing_token!
    assert!(
        c.lock_acquire(lk.object_id, "h1", LockMode::Exclusive, 5_000, 0)
            .is_err()
    );

    // 4. QueueGet durable auto-ack MUST fail WITHOUT popping msg0!
    assert!(
        c.queue_get_with_durability(q.object_id, "r", 1, 0, 0, true, true)
            .is_err()
    );
    assert_eq!(c.queue_stats(q.object_id).unwrap().queued, 1);

    // 5. DictCas, DictTx, DictClear, CounterAdd/Set/Cas MUST NOT mutate when WAL fails!
    assert!(
        c.dict_cas(dict.object_id, b"k", Some(b"v0"), Some(b"v1"), true)
            .is_err()
    );
    assert!(c.dict_clear(dict.object_id, true).is_err());
    assert_eq!(
        c.dict_get(dict.object_id, &["k"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"v0"
    );
    assert!(c.counter_add(cnt.object_id, 5, true).is_err());
    assert!(c.counter_set(cnt.object_id, 9, true).is_err());
    assert!(c.counter_cas(cnt.object_id, 0, 7, true).is_err());
    assert_eq!(c.counter_get(cnt.object_id, false).unwrap(), 0);

    // Re-enable WAL -> ALL operations now succeed cleanly from unmutated state!
    log.fail_writes.store(false, Ordering::SeqCst);
    let g1 = c
        .lock_acquire(lk.object_id, "h1", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    assert_eq!(
        g1.fencing_token, 1,
        "failed WAL commit must not advance fencing_token"
    );
    // Also verify LockRenew, LockRelease, FutureSubscribe, FutureAckNotification, and QueueAck
    // do NOT mutate state when WAL commit fails!
    let mut mq_req = CreateOrOpenReq::named(ObjectKind::Queue, "b4", "mq");
    mq_req.durable_default = true;
    let mq = c.create_or_open(&mq_req).unwrap();
    c.queue_put_batch(mq.object_id, &[b"m1"], true).unwrap();
    let del_m1 = c.queue_get(mq.object_id, "w", 1, 0, 60_000, false).unwrap();

    log.fail_writes.store(true, Ordering::SeqCst);
    assert!(
        c.lock_renew(lk.object_id, "h1", g1.fencing_token, 60_000)
            .is_err()
    );
    assert_eq!(
        c.lock_check(lk.object_id, "h1", g1.fencing_token)
            .unwrap()
            .expires_at_ms,
        g1.expires_at_ms,
        "failed WAL LockRenew must not extend expires_at_ms"
    );
    assert!(
        c.lock_release(lk.object_id, "h1", g1.fencing_token)
            .is_err()
    );
    assert!(
        c.lock_check(lk.object_id, "h1", g1.fencing_token).is_ok(),
        "failed WAL LockRelease must not release the lock"
    );
    assert!(
        c.future_subscribe(fut.object_id, fut.read_token, "sub-fail", 0)
            .is_err()
    );
    assert!(
        c.queue_ack(mq.object_id, &[del_m1[0].delivery_id], true)
            .is_err()
    );
    assert_eq!(
        c.queue_stats(mq.object_id).unwrap().in_flight,
        1,
        "failed WAL QueueAck must leave item in-flight"
    );

    log.fail_writes.store(false, Ordering::SeqCst);
    c.future_resolve(fut.object_id, fut.write_token, false, 0, b"ok-now")
        .unwrap();
    let sub_ok = c
        .future_subscribe(fut.object_id, fut.read_token, "sub-fail", 0)
        .unwrap();
    assert!(sub_ok.delivered);
    // Inject WAL failure on FutureAckNotification -> must still redeliver afterward!
    log.fail_writes.store(true, Ordering::SeqCst);
    assert!(
        c.future_ack_notification(fut.object_id, sub_ok.delivery_id)
            .is_err()
    );
    log.fail_writes.store(false, Ordering::SeqCst);
    let sub_redel = c
        .future_subscribe(fut.object_id, fut.read_token, "sub-fail", 0)
        .unwrap();
    assert!(
        sub_redel.delivered,
        "failed WAL FutureAckNotification must not mark subscriber acked"
    );
    assert!(
        c.future_ack_notification(fut.object_id, sub_ok.delivery_id)
            .unwrap()
    );
    assert_eq!(
        c.queue_ack(mq.object_id, &[del_m1[0].delivery_id], true)
            .unwrap(),
        1
    );

    let got_q = c
        .queue_get_with_durability(q.object_id, "r", 1, 0, 0, true, true)
        .unwrap();
    assert_eq!(got_q.len(), 1);
    assert_eq!(got_q[0].payload, b"msg0");

    // 6. Mixed non-durable + durable QueuePut followed by durable QueueAck + restart:
    // WAL_CMD_QUEUE_PUT_V2 records explicit `first_seq` so WAL_CMD_QUEUE_ACK_SEQS aligns across restart!
    let tmp = TempDirGuard::new("b4-queue-seq");
    {
        let wlog = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let s = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                wlog,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let h = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), s)
            .unwrap()
            .spawn();
        let mut qc = DataClient::connect(h.bound_addr()).unwrap();
        let q2 = qc
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "b4", "mixed-q"))
            .unwrap();
        // Non-durable put gets seq 0; durable put gets seq 1 & 2!
        qc.queue_put_batch(q2.object_id, &[b"ephemeral-0"], false)
            .unwrap();
        let dur_put = qc
            .queue_put_batch(q2.object_id, &[b"durable-1", b"durable-2"], true)
            .unwrap();
        assert_eq!(dur_put.first_seq, 1);
        // Consume ephemeral-0 (seq 0) and durable-1 (seq 1), durably acking durable-1!
        let del = qc.queue_get(q2.object_id, "w", 2, 0, 5_000, false).unwrap();
        assert_eq!(del[1].seq, 1);
        qc.queue_ack(q2.object_id, &[del[1].delivery_id], true)
            .unwrap();
    }
    // Restart from WAL -> durable-1 MUST stay acked, ONLY durable-2 remains!
    {
        let wlog2 = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let s2 = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                wlog2,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let h2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), s2)
            .unwrap()
            .spawn();
        let mut qc2 = DataClient::connect(h2.bound_addr()).unwrap();
        let q2 = qc2
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "b4", "mixed-q"))
            .unwrap();
        let rem = qc2
            .queue_get(q2.object_id, "w", 10, 0, 5_000, false)
            .unwrap();
        assert_eq!(rem.len(), 1);
        assert_eq!(rem[0].seq, 2);
        assert_eq!(rem[0].payload, b"durable-2");
    }
}

#[test]
fn b6_crdt_dirty_gen_preserves_concurrent_writes_during_sync() {
    use rvisor_infra_data::BlobSpiller;
    use rvisor_infra_data::StoredValue;
    use rvisor_infra_data::counter::CounterObject;
    use rvisor_infra_data::dict::DictObject;

    let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 64 * 1024);

    // 1. DictObject dirty_gen tracking
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"k1".to_vec(), StoredValue::from_slice(b"v1"))], 100);
    let (snap_gen, deltas1) = dict.export_dirty_deltas_with_gen(&spiller).unwrap();
    assert_eq!(deltas1.len(), 1);

    // Concurrent local writes land BEFORE the network RPC finishes!
    dict.put_batch(
        vec![
            (b"k1".to_vec(), StoredValue::from_slice(b"v2")),
            (b"k2".to_vec(), StoredValue::from_slice(b"v3")),
        ],
        200,
    );

    // RPC finishes -> clear ONLY up to snap_gen!
    dict.clear_dirty_up_to(snap_gen);
    assert!(
        dict.has_dirty_deltas(),
        "concurrent Dict writes must remain dirty after clear_dirty_up_to(snap_gen)"
    );
    let (snap_gen2, deltas2) = dict.export_dirty_deltas_with_gen(&spiller).unwrap();
    assert_eq!(deltas2.len(), 2);
    dict.clear_dirty_up_to(snap_gen2);
    assert!(!dict.has_dirty_deltas());

    // 2. CounterObject dirty_gen tracking
    let cnt = CounterObject::new(Consistency::Regional, 1, None, None).unwrap();
    cnt.add(10).unwrap();
    let (c_gen1, slots1) = cnt.export_delta_with_gen();
    assert_eq!(slots1[0].pos, 10);

    // Concurrent increment during RPC!
    cnt.add(5).unwrap();
    cnt.clear_dirty_up_to(c_gen1);
    assert!(
        cnt.is_dirty(),
        "concurrent Counter update must remain dirty after clear_dirty_up_to(c_gen1)"
    );
    let (c_gen2, slots2) = cnt.export_delta_with_gen();
    assert_eq!(slots2[0].pos, 15);
    cnt.clear_dirty_up_to(c_gen2);
    assert!(!cnt.is_dirty());
}

#[test]
fn m1_inflight_streams_scoped_by_conn_id() {
    let svc = Arc::new(DataService::in_memory());
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut setup = DataClient::connect(srv.bound_addr()).unwrap();
    let ring = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "m1", "r"))
        .unwrap();

    // Two clients BOTH park on stream_id = 1; a third client calling cancel_stream(1) MUST NOT
    // cancel or clobber either one!
    let wait_registered = |n: usize| {
        let by = Instant::now() + Duration::from_secs(30);
        while svc.inflight_streams_with_id(1) != n {
            assert!(Instant::now() < by, "never exactly {n} streams with id 1");
            thread::sleep(Duration::from_millis(1));
        }
    };
    let addr = srv.bound_addr().clone();
    let oid = ring.object_id;
    let parked_fetch = |reader: &'static str| {
        let a = addr.clone();
        thread::spawn(move || {
            let mut c = DataClient::connect(&a).unwrap();
            let t = Instant::now();
            let got = c.ring_fetch(oid, reader, 0, 10, 0, 30_000);
            (got, t.elapsed())
        })
    };
    let w1 = parked_fetch("r1");
    let w2 = parked_fetch("r2");
    wait_registered(2);
    assert!(!setup.cancel_stream(1).unwrap());
    setup.ring_append_batch(oid, &[b"hello"], false).unwrap();
    for w in [w1, w2] {
        let (got, waited) = w.join().unwrap();
        assert_eq!(got.unwrap().items[0].payload, b"hello");
        assert!(
            waited < Duration::from_secs(10),
            "append woke fetch after {waited:?}"
        );
    }

    // Same conn_id cancellation cancels ONLY that (conn_id, stream_id) and leaves other conn_id
    // untouched!
    let mut req = BinWriter::new();
    req.write_u64(oid);
    req.write_str("r3");
    req.write_u64(1);
    req.write_u32(10);
    req.write_u32(0);
    req.write_u32(30_000);
    let req_bytes = req.into_vec();

    // The finished fetches above may still be unregistering.
    wait_registered(0);
    let svc_b = Arc::clone(&svc);
    let p_b = req_bytes.clone();
    let t_b = thread::spawn(move || {
        let mut out = BinWriter::new();
        let t = Instant::now();
        let res = svc_b
            .dispatch_frame_for_conn(200, Opcode::RingFetch, 0, 1, p_b, &mut out)
            .0;
        (res, t.elapsed())
    });
    wait_registered(1);
    let svc_a = Arc::clone(&svc);
    let p_a = req_bytes;
    let t_a = thread::spawn(move || {
        let mut out = BinWriter::new();
        svc_a
            .dispatch_frame_for_conn(100, Opcode::RingFetch, 0, 1, p_a, &mut out)
            .0
    });
    wait_registered(2);
    assert!(svc.cancel_stream_for_conn(100, 1));
    assert_eq!(
        t_a.join().unwrap().unwrap_err().status_code(),
        StatusCode::Cancelled
    );
    // conn 200 MUST still be alive until woken by append! The cancel woke it too; give a wrongly
    // cancelled fetch time to return before data could satisfy it.
    let grace = Instant::now() + Duration::from_millis(100);
    while !t_b.is_finished() && Instant::now() < grace {
        thread::sleep(Duration::from_millis(1));
    }
    setup.ring_append_batch(oid, &[b"for-200"], false).unwrap();
    let (res_b, waited_b) = t_b.join().unwrap();
    assert!(res_b.is_ok());
    assert!(
        waited_b < Duration::from_secs(10),
        "append woke conn 200 after {waited_b:?}"
    );
}

#[test]
fn forward_raw_strips_the_grant_flag_and_preserves_stale_ok() {
    use rvisor_infra_data::proto::{
        FLAG_GRANT, FLAG_STALE_OK, FrameHeader, read_raw_frame, write_frame,
    };
    use rvisor_infra_data::replication::RemoteRegionPool;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer = thread::spawn(move || {
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out accepting peer request"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let request = read_raw_frame(&mut stream, &mut Vec::new())
            .unwrap()
            .unwrap();
        let reply = FrameHeader::response(Opcode::CounterGet, StatusCode::Ok, request.stream_id, 8);
        write_frame(&mut stream, &reply, &0i64.to_le_bytes()).unwrap();
        request.flags
    });

    let pool = RemoteRegionPool::new(HashMap::from([("home".into(), addr)]));
    pool.forward_raw(
        "home",
        Opcode::CounterGet,
        FLAG_GRANT | FLAG_STALE_OK,
        &1u64.to_le_bytes(),
    )
    .unwrap();
    assert_eq!(peer.join().unwrap(), FLAG_STALE_OK);
}

#[test]
fn m2_remote_region_pool_no_non_idempotent_retry_and_concurrent_pooling() {
    use rvisor_infra_data::proto::{FrameHeader, read_raw_frame, write_frame};
    use rvisor_infra_data::replication::{RemoteRegionPool, read_timeout_for_request};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    // 1. Non-idempotent CounterAdd MUST NEVER be retried after request bytes are written!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_addr = listener.local_addr().unwrap().to_string();
    let received_non_idemp = Arc::new(AtomicUsize::new(0));
    let recv_c = Arc::clone(&received_non_idemp);
    let mock_thread = thread::spawn(move || {
        // Expect 1 connection for CounterAdd (drops without reply), then 2 connections for
        // idempotent CounterGet (drops first, replies on second).
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = Vec::new();
            let _ = read_raw_frame(&mut s, &mut buf);
            recv_c.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
        // Connection 2: idempotent CounterGet attempt 1 -> drop without reply
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = Vec::new();
            let _ = read_raw_frame(&mut s, &mut buf);
            drop(s);
        }
        // Connection 3: idempotent CounterGet attempt 2 -> reply 77i64!
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = Vec::new();
            if let Ok(Some(raw)) = read_raw_frame(&mut s, &mut buf) {
                let payload = 77i64.to_le_bytes();
                let resp =
                    FrameHeader::response(Opcode::CounterGet, StatusCode::Ok, raw.stream_id, 8);
                let _ = write_frame(&mut s, &resp, &payload);
            }
        }
    });

    let mut map = HashMap::new();
    map.insert("mock".to_owned(), mock_addr);
    let pool = RemoteRegionPool::new(map);

    let mut add_w = BinWriter::new();
    add_w.write_u64(1);
    add_w.write_i64(5);
    let err = pool
        .forward_raw("mock", Opcode::CounterAdd, 0, add_w.as_slice())
        .unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)),
        "a write dropped after it was sent has an unknown outcome, got {err:?}"
    );
    assert_eq!(
        received_non_idemp.load(Ordering::SeqCst),
        1,
        "non-idempotent CounterAdd MUST NOT be retried after write"
    );

    let mut get_w = BinWriter::new();
    get_w.write_u64(1);
    let (_hdr, resp) = pool
        .forward_raw("mock", Opcode::CounterGet, 0, get_w.as_slice())
        .expect("idempotent CounterGet should succeed on retry");
    assert_eq!(i64::from_le_bytes(resp.try_into().unwrap()), 77);
    mock_thread.join().unwrap();

    // 2. Per-call read timeout derived from wait_ms = max(5s, wait_ms + 5s)
    let mut fa = BinWriter::new();
    fa.write_u64(1);
    fa.write_u128(2);
    fa.write_u32(8_000);
    assert_eq!(
        read_timeout_for_request(Opcode::FutureAwait, fa.as_slice()),
        Duration::from_secs(13)
    );

    // 3. Pooled concurrent forwarding: a long-poll Global FutureAwait does NOT head-of-line block
    // concurrent forwarded Global DictPut/DictGet!
    let tmp = TempDirGuard::new("m2-pool");
    let home_sock = tmp.path().join("home.sock");
    let edge_sock = tmp.path().join("edge.sock");
    let home_addr = format!("unix://{}", home_sock.display());

    let home_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "home".into(),
                region_id: 1,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let _home = DataServer::bind(ListenEndpoint::Unix(home_sock), home_svc)
        .unwrap()
        .spawn();

    let mut remotes = HashMap::new();
    remotes.insert("home".into(), home_addr);
    let edge_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "edge".into(),
                region_id: 2,
                remote_regions: remotes,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let edge = DataServer::bind(ListenEndpoint::Unix(edge_sock.clone()), edge_svc)
        .unwrap()
        .spawn();

    let mut ce = DataClient::connect(edge.bound_addr()).unwrap();
    let mut freq = CreateOrOpenReq::named(ObjectKind::Future, "m2", "gf");
    freq.consistency = Consistency::Global;
    freq.home_region = "home".into();
    let gf = ce.create_or_open(&freq).unwrap();

    let mut dreq = CreateOrOpenReq::named(ObjectKind::Dict, "m2", "gd");
    dreq.consistency = Consistency::Global;
    dreq.home_region = "home".into();
    let gd = ce.create_or_open(&dreq).unwrap();

    let edge_sock_clone = edge_sock.clone();
    let gf_id = gf.object_id;
    let gf_rt = gf.read_token;
    let long_poll = thread::spawn(move || {
        let mut c2 = DataClient::connect_unix(&edge_sock_clone).unwrap();
        c2.future_await(gf_id, gf_rt, 30_000).unwrap()
    });
    thread::sleep(Duration::from_millis(50));

    // While FutureAwait is parked on forwarded connection #1, DictPut MUST finish immediately on
    // pooled connection #2 without head-of-line blocking!
    let t0 = Instant::now();
    ce.dict_put(gd.object_id, &[("fast", "yes")], false)
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "forwarded DictPut was head-of-line blocked by FutureAwait: {:?}",
        t0.elapsed()
    );
    ce.future_resolve(gf.object_id, gf.write_token, false, 0, b"done")
        .unwrap();
    let awaited = long_poll.join().unwrap();
    assert!(awaited.resolved);
    assert_eq!(awaited.payload, b"done");
}

#[test]
fn m3_server_bounds_max_connections() {
    let svc = Arc::new(DataService::in_memory());
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_max_connections(2)
        .spawn();

    let mut c1 = DataClient::connect(srv.bound_addr()).unwrap();
    let mut c2 = DataClient::connect(srv.bound_addr()).unwrap();
    assert_eq!(c1.ping(1).unwrap().0, 1);
    assert_eq!(c2.ping(2).unwrap().0, 2);

    // 3rd concurrent client MUST be shed cleanly while c1 & c2 remain healthy!
    let mut c3 = DataClient::connect(srv.bound_addr()).unwrap();
    c3.set_timeouts(
        Some(Duration::from_millis(500)),
        Some(Duration::from_millis(500)),
    )
    .unwrap();
    assert!(
        c3.ping(3).is_err(),
        "3rd connection should be shed when max_connections=2"
    );
    assert_eq!(c1.ping(10).unwrap().0, 10);
    assert_eq!(c2.ping(20).unwrap().0, 20);

    // Dropping c2 frees a slot so a new client can connect and ping!
    drop(c2);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut c4) = DataClient::connect(srv.bound_addr())
            && c4.ping(4).is_ok()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "new connection should succeed after dropping an existing connection"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn m4_reaped_durable_ephemeral_objects_do_not_resurrect_after_restart() {
    let tmp = TempDirGuard::new("m4-reap-restart");
    let clock = Arc::new(ManualClock::new(100_000));
    {
        let log = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                Arc::new(MemoryStore::new()),
                clock.clone(),
            )
            .unwrap(),
        );
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .unwrap()
            .spawn();
        let mut c = DataClient::connect(srv.bound_addr()).unwrap();

        // 1. Durable ephemeral Lock bound to a session -> reaped by CloseSession!
        let (sid, _) = c.open_session(10_000, "ephem-sess").unwrap();
        let eph_lock = c
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Lock, "m4", sid))
            .unwrap();
        c.lock_acquire(eph_lock.object_id, "h1", LockMode::Exclusive, 10_000, 0)
            .unwrap();
        assert_eq!(c.close_session(sid).unwrap(), 1);

        // 2. Standalone durable ephemeral Future (short TTL) -> reaped by tick_reaper!
        let mut eph_fut_req = CreateOrOpenReq::ephemeral(ObjectKind::Future, "m4", 0);
        eph_fut_req.ttl_ms = 500;
        let eph_fut = c.create_or_open(&eph_fut_req).unwrap();
        c.future_resolve(eph_fut.object_id, eph_fut.write_token, false, 0, b"bye")
            .unwrap();
        clock.advance_ms(1_000);
        svc.tick_reaper();
        assert!(c.list_objects("m4", None).unwrap().is_empty());
    }

    // Restart from the same WAL -> NEITHER reaped ephemeral Lock nor Future may resurrect!
    let log2 = Arc::new(
        LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let svc2 = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log2,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc2)
        .unwrap()
        .spawn();
    let mut c2 = DataClient::connect(srv2.bound_addr()).unwrap();
    assert!(
        c2.list_objects("m4", None).unwrap().is_empty(),
        "reaped durable ephemeral Lock/Future MUST NOT resurrect after WAL restart"
    );
}

#[test]
fn m5_lock_cancel_rwlock_shared_replay() {
    use rvisor_infra_data::Clock;
    use rvisor_infra_data::lock::LockObject;
    use std::sync::atomic::AtomicBool;

    // 1. LockObject::acquire checks cancel BEFORE try_acquire after waking from cv.wait_timeout!
    let clock = Arc::new(ManualClock::new(1_000));
    let shutdown = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));
    let lock = Arc::new(LockObject::new(ObjectKind::Lock, 10_000));
    let g1 = lock
        .acquire(
            "h1",
            LockMode::Exclusive,
            10_000,
            0,
            clock.as_ref(),
            &shutdown,
            None,
        )
        .unwrap();

    let lock_w = Arc::clone(&lock);
    let clk_w = Arc::clone(&clock);
    let sh_w = Arc::clone(&shutdown);
    let can_w = Arc::clone(&cancel);
    let waiter = thread::spawn(move || {
        lock_w.acquire(
            "h2",
            LockMode::Exclusive,
            10_000,
            60_000,
            clk_w.as_ref(),
            &sh_w,
            Some(&can_w),
        )
    });
    // The waiter holds the lock's mutex from registering until it parks in the condvar wait.
    let parked_by = Instant::now() + Duration::from_secs(30);
    while lock.waiters() == 0 && Instant::now() < parked_by {
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(lock.waiters(), 1, "waiter never parked");
    // Set cancel AND release h1 so waiter wakes up when lock IS free -> MUST return Cancelled,
    // NOT steal the lock!
    cancel.store(true, Ordering::SeqCst);
    lock.release("h1", g1.fencing_token, clock.now_ms())
        .unwrap();
    assert_eq!(
        waiter.join().unwrap().unwrap_err().status_code(),
        StatusCode::Cancelled
    );
    // Lock MUST still be free so h3 can acquire immediately!
    let g3 = lock
        .acquire(
            "h3",
            LockMode::Exclusive,
            10_000,
            0,
            clock.as_ref(),
            &shutdown,
            None,
        )
        .expect("cancelled waiter must not have stolen the lock");
    assert!(g3.fencing_token > g1.fencing_token);

    // 2. RWLock replay_grant evicts expired non-Shared grants when replaying Shared!
    let tmp = TempDirGuard::new("m5-rwlock-replay");
    let clk = Arc::new(ManualClock::new(10_000));
    let excl_tok;
    {
        let log = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                Arc::new(MemoryStore::new()),
                clk.clone(),
            )
            .unwrap(),
        );
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .unwrap()
            .spawn();
        let mut c = DataClient::connect(srv.bound_addr()).unwrap();
        let rw = c
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::RWLock, "m5", "rw"))
            .unwrap();
        // Acquire Exclusive with short TTL (500ms) and let it expire WITHOUT release!
        excl_tok = c
            .lock_acquire(rw.object_id, "writer", LockMode::Exclusive, 500, 0)
            .unwrap()
            .fencing_token;
        clk.advance_ms(1_000);
        // Acquire Shared (supersedes expired Exclusive in WAL!).
        c.lock_acquire(rw.object_id, "reader1", LockMode::Shared, 30_000, 0)
            .unwrap();
    }
    // Restart from WAL -> old Exclusive grant MUST have been evicted during Shared replay!
    {
        let log2 = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let svc2 = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log2,
                Arc::new(MemoryStore::new()),
                clk.clone(),
            )
            .unwrap(),
        );
        let srv2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc2)
            .unwrap()
            .spawn();
        let mut c2 = DataClient::connect(srv2.bound_addr()).unwrap();
        let rw = c2
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::RWLock, "m5", "rw"))
            .unwrap();
        // Second Shared reader MUST succeed immediately!
        c2.lock_acquire(rw.object_id, "reader2", LockMode::Shared, 30_000, 0)
            .expect(
                "second shared reader must not be blocked by stale exclusive grant after replay",
            );
        // Stale Exclusive holder MUST get LockTaken!
        assert_eq!(
            c2.lock_check(rw.object_id, "writer", excl_tok)
                .unwrap_err()
                .status_code(),
            StatusCode::LockTaken
        );
    }
}

#[test]
fn m6_counter_checked_u64_overflow_and_regional_bounds_rejected() {
    use rvisor_infra_data::CounterDeltaSlot;
    use rvisor_infra_data::counter::CounterObject;

    let (_handle, mut client) = spawn_in_memory_server();

    // 1. Bounded Regional counter MUST be rejected with InvalidArgument!
    let mut bad_req = CreateOrOpenReq::named(ObjectKind::Counter, "m6", "reg-bounded");
    bad_req.consistency = Consistency::Regional;
    bad_req.min_val = Some(10);
    assert_eq!(
        client.create_or_open(&bad_req).unwrap_err().status_code(),
        StatusCode::InvalidArgument
    );

    // 2. Checked u64 overflow on Regional PN-Counter slot (never silent saturating_add)!
    let cnt = CounterObject::new(Consistency::Regional, 1, None, None).unwrap();
    cnt.merge_delta(&[CounterDeltaSlot {
        region_id: 1,
        pos: u64::MAX - 5,
        neg: u64::MAX - 5,
    }]);
    assert_eq!(cnt.get(), 0);
    // Adding +10 overflows pos slot past u64::MAX even though net value is 0 -> InvalidArgument!
    assert_eq!(
        cnt.add(10).unwrap_err().status_code(),
        StatusCode::InvalidArgument
    );
    assert_eq!(cnt.get(), 0);
    // Adding -10 overflows neg slot past u64::MAX -> InvalidArgument!
    assert_eq!(
        cnt.add(-10).unwrap_err().status_code(),
        StatusCode::InvalidArgument
    );
    assert_eq!(cnt.get(), 0);
}

#[test]
fn m7_live_blob_roots_dict_put_no_orphan_and_blob_error_preserves_messages() {
    use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta};
    use rvisor_infra_data::FrameHeader;
    use std::sync::atomic::AtomicBool;

    struct ToggleFailBlobStore {
        inner: MemoryStore,
        fail_get: AtomicBool,
    }

    impl BlobStore for ToggleFailBlobStore {
        fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
            self.inner.put(id, data)
        }
        fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
            if self.fail_get.load(Ordering::SeqCst) {
                return Err(BlobError::Io(std::io::Error::other(
                    "injected blob read failure",
                )));
            }
            self.inner.get(id)
        }
        fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
            if self.fail_get.load(Ordering::SeqCst) {
                return Err(BlobError::Io(std::io::Error::other(
                    "injected blob read failure",
                )));
            }
            self.inner.get_range(id, offset, len)
        }
        fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            self.inner.head(id)
        }
        fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
            self.inner.delete(id, expected_version)
        }
        fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            self.inner.list(class)
        }
    }

    let blobs = Arc::new(ToggleFailBlobStore {
        inner: MemoryStore::new(),
        fail_get: AtomicBool::new(false),
    });
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                blob_spill_threshold: 1024,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            blobs.clone(),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();

    // 1. Malformed DictPut (trailing bytes + non-existent object_id) with large payload MUST NOT
    // spill orphan blobs into BlobStore!
    let big = vec![0xABu8; 4096];
    let mut bad_put = BinWriter::new();
    bad_put.write_u64(999_999); // non-existent object
    bad_put.write_u32(1);
    bad_put.write_bytes(b"k");
    bad_put.write_bytes(&big);
    bad_put.write_u8(0xFF); // trailing garbage!
    let mut raw = Vec::new();
    raw.extend_from_slice(
        &FrameHeader::request(Opcode::DictPut, 0, 50, bad_put.len() as u32).encode(),
    );
    raw.extend_from_slice(bad_put.as_slice());
    c.write_raw_bytes(&raw).unwrap();
    let (hdr, _) = c.read_raw_unvalidated().unwrap().unwrap();
    assert_eq!(hdr.status, StatusCode::InvalidFrame as u16);
    assert!(
        blobs.list(None).unwrap().is_empty(),
        "malformed DictPut MUST NOT write orphan blobs"
    );

    // Also wrong object kind MUST NOT spill orphan blobs!
    let ring = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "m7", "ring"))
        .unwrap();
    assert_eq!(
        c.dict_put(ring.object_id, &[(&b"k"[..], big.as_slice())], false)
            .unwrap_err()
            .status_code(),
        StatusCode::KindMismatch
    );
    assert!(
        blobs.list(None).unwrap().is_empty(),
        "KindMismatch DictPut MUST NOT write orphan blobs"
    );

    // 2. live_blob_roots() tracks live blobs across Dict, Ring, Queue, Future!
    let dict = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "m7", "dict"))
        .unwrap();
    let mut qreq = CreateOrOpenReq::named(ObjectKind::Queue, "m7", "q");
    qreq.obj_flags = OBJ_FLAG_SINGLE_READER;
    let q = c.create_or_open(&qreq).unwrap();
    let fut = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "m7", "fut"))
        .unwrap();

    let b1 = vec![1u8; 4096];
    let b2 = vec![2u8; 4096];
    let b3 = vec![3u8; 4096];
    let b4 = vec![4u8; 4096];
    c.dict_put(dict.object_id, &[(&b"k"[..], b1.as_slice())], false)
        .unwrap();
    c.ring_append_batch(ring.object_id, &[b2.as_slice()], false)
        .unwrap();
    c.queue_put_batch(q.object_id, &[b3.as_slice()], false)
        .unwrap();
    c.future_resolve(fut.object_id, fut.write_token, false, 0, &b4)
        .unwrap();
    assert_eq!(svc.live_blob_roots().len(), 4);

    // 3. Failing BlobStore::get on RingFetch & QueueGet fast-path MUST NOT advance cursor or pop
    // the queue entry!
    blobs.fail_get.store(true, Ordering::SeqCst);
    assert_eq!(
        c.ring_fetch(ring.object_id, "r1", u64::MAX, 10, 0, 0)
            .unwrap_err()
            .status_code(),
        StatusCode::InternalError
    );
    assert_eq!(
        c.queue_get(q.object_id, "c1", 10, 0, 0, true)
            .unwrap_err()
            .status_code(),
        StatusCode::InternalError
    );
    assert_eq!(c.queue_stats(q.object_id).unwrap().queued, 1);
    assert_eq!(c.queue_stats(q.object_id).unwrap().total_acked, 0);

    // Recover BlobStore -> BOTH RingFetch and QueueGet deliver their exact full payloads!
    blobs.fail_get.store(false, Ordering::SeqCst);
    let rf = c
        .ring_fetch(ring.object_id, "r1", u64::MAX, 10, 0, 0)
        .unwrap();
    assert_eq!(rf.items.len(), 1);
    assert_eq!(rf.items[0].payload, b2);
    let qg = c.queue_get(q.object_id, "c1", 10, 0, 0, true).unwrap();
    assert_eq!(qg.len(), 1);
    assert_eq!(qg[0].payload, b3);
    // Queue item popped -> live_blob_roots drops from 4 to 3!
    assert_eq!(svc.live_blob_roots().len(), 3);
}

#[test]
fn minor_fixes_rlock_ttl_dict_tx_replay_global_sync_and_delete_forward() {
    // 1. RLock reentrant acquire MUST NEVER shrink outer lease TTL!
    let clock = Arc::new(ManualClock::new(50_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .spawn();
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();
    let rlk = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::RLock, "min", "rlk"))
        .unwrap();
    let outer = c
        .lock_acquire(rlk.object_id, "h1", LockMode::Reentrant, 10_000, 0)
        .unwrap();
    assert_eq!(outer.expires_at_ms, 60_000);
    let inner = c
        .lock_acquire(rlk.object_id, "h1", LockMode::Reentrant, 100, 0)
        .unwrap();
    assert_eq!(inner.reentrant_depth, 2);
    assert_eq!(
        inner.expires_at_ms, 60_000,
        "reentrant inner acquire with shorter TTL must not shrink outer lease"
    );

    // 2. SyncDictDelta & SyncCounterDelta MUST reject Consistency::Global objects!
    let mut gdict_req = CreateOrOpenReq::named(ObjectKind::Dict, "min", "gdict");
    gdict_req.consistency = Consistency::Global;
    c.create_or_open(&gdict_req).unwrap();
    assert_eq!(
        c.sync_dict_delta(
            "min",
            "gdict",
            2,
            &[DictDeltaEntry {
                key: b"k".to_vec(),
                deleted: false,
                hlc_ms: 1,
                logical: 0,
                region_id: 2,
                value: b"v".to_vec(),
            }],
        )
        .unwrap_err()
        .status_code(),
        StatusCode::InvalidArgument
    );

    let mut gcnt_req = CreateOrOpenReq::named(ObjectKind::Counter, "min", "gcnt");
    gcnt_req.consistency = Consistency::Global;
    c.create_or_open(&gcnt_req).unwrap();
    assert_eq!(
        c.sync_counter_delta("min", "gcnt", 2, &[])
            .unwrap_err()
            .status_code(),
        StatusCode::InvalidArgument
    );

    // 3. DictTx WAL replay applies atomically with a SINGLE version bump!
    let tmp = TempDirGuard::new("minor-dict-tx");
    let tx_ver;
    {
        let log = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let s = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let h = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), s)
            .unwrap()
            .spawn();
        let mut tc = DataClient::connect(h.bound_addr()).unwrap();
        let d = tc
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "min", "txd"))
            .unwrap();
        let (_, v) = tc
            .dict_tx(
                d.object_id,
                &[(b"a".as_slice(), 0u64), (b"b".as_slice(), 0u64)],
                &[
                    DictTxWrite::Put {
                        key: b"a".to_vec(),
                        value: b"1".to_vec(),
                    },
                    DictTxWrite::Put {
                        key: b"b".to_vec(),
                        value: b"2".to_vec(),
                    },
                ],
                true,
            )
            .unwrap();
        tx_ver = v;
    }
    {
        let log2 = Arc::new(
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let s2 = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log2,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let h2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), s2)
            .unwrap()
            .spawn();
        let mut tc2 = DataClient::connect(h2.bound_addr()).unwrap();
        let d = tc2
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "min", "txd"))
            .unwrap();
        let got = tc2.dict_get(d.object_id, &["a", "b"], false).unwrap();
        assert_eq!(got[0].as_ref().unwrap().version, tx_ver);
        assert_eq!(got[1].as_ref().unwrap().version, tx_ver);
    }

    // 4. handle_delete_object propagates forwarding errors on remote Global objects!
    let tmp_g = TempDirGuard::new("minor-del-global");
    let home_sock = tmp_g.path().join("home.sock");
    let edge_sock = tmp_g.path().join("edge.sock");
    let home_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "home".into(),
                region_id: 1,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let home = DataServer::bind(ListenEndpoint::Unix(home_sock.clone()), home_svc)
        .unwrap()
        .spawn();

    let mut remotes = HashMap::new();
    remotes.insert("home".into(), format!("unix://{}", home_sock.display()));
    let edge_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "edge".into(),
                region_id: 2,
                remote_regions: remotes,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let edge = DataServer::bind(ListenEndpoint::Unix(edge_sock), edge_svc)
        .unwrap()
        .spawn();

    let mut ec = DataClient::connect(edge.bound_addr()).unwrap();
    let mut greq = CreateOrOpenReq::named(ObjectKind::Dict, "min", "del-g");
    greq.consistency = Consistency::Global;
    greq.home_region = "home".into();
    let gd = ec.create_or_open(&greq).unwrap();
    // Shut down home region -> DeleteObject on edge MUST return an error and NOT silently delete!
    home.shutdown();
    assert!(
        ec.delete_object(gd.object_id).is_err(),
        "DeleteObject must propagate forwarding error when home region is unreachable"
    );
    assert_eq!(ec.list_objects("min", None).unwrap().len(), 1);
}

#[test]
fn pipelined_durable_burst_ordering_errors_and_crash_recovery() {
    use rvisor_infra_data::BoundAddress;
    use rvisor_infra_data::proto::{BinReader, FLAG_DURABLE, FrameHeader, write_frame};
    use std::io::Read;
    use std::net::TcpStream;

    let tmp = TempDirGuard::new("durable-burst-recover");
    let wal_dir = tmp.path().join("wal");

    let send_raw_burst = |addr: &BoundAddress, frames: &[(Opcode, u16, u64, Vec<u8>)]| {
        let BoundAddress::Tcp(sa) = addr else {
            panic!("expected TCP endpoint");
        };
        let mut stream = TcpStream::connect(sa).expect("connect tcp");
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut wire = Vec::new();
        for (op, flags, sid, payload) in frames {
            let hdr = FrameHeader::request(*op, *flags, *sid, payload.len() as u32);
            write_frame(&mut wire, &hdr, payload).unwrap();
        }
        stream.write_all(&wire).unwrap();
        stream.flush().unwrap();

        let mut reader = BufReader::new(stream);
        let mut out = Vec::with_capacity(frames.len());
        let mut hdr_buf = [0u8; 24];
        for _ in 0..frames.len() {
            reader.read_exact(&mut hdr_buf).unwrap();
            let raw = RawFrameHeader::decode(&hdr_buf);
            let hdr = raw.validate(true).unwrap();
            let mut body = vec![0u8; hdr.payload_len as usize];
            reader.read_exact(&mut body).unwrap();
            out.push((hdr, body));
        }
        out
    };

    let (cnt_id, bounded_id, dict_id, ring_id, queue_id);
    {
        let log = Arc::new(
            LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .unwrap()
            .spawn();
        let mut c = DataClient::connect(srv.bound_addr()).unwrap();

        cnt_id = c
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "burst",
                "c-unbounded",
            ))
            .unwrap()
            .object_id;
        let mut breq = CreateOrOpenReq::named(ObjectKind::Counter, "burst", "c-bounded");
        breq.consistency = Consistency::Global;
        breq.min_val = Some(0);
        breq.max_val = Some(3);
        bounded_id = c.create_or_open(&breq).unwrap().object_id;
        dict_id = c
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "burst", "d"))
            .unwrap()
            .object_id;
        ring_id = c
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "burst", "r"))
            .unwrap()
            .object_id;
        queue_id = c
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "burst", "q"))
            .unwrap()
            .object_id;

        // 1. Single-object 16-frame CounterAdd durable burst: exact sequential 1..=16 responses!
        let mut f1 = Vec::new();
        for i in 1..=16u64 {
            let mut w = BinWriter::with_capacity(16);
            w.write_u64(cnt_id);
            w.write_i64(1);
            f1.push((Opcode::CounterAdd, FLAG_DURABLE, i, w.into_vec()));
        }
        let r1 = send_raw_burst(srv.bound_addr(), &f1);
        for (idx, (hdr, body)) in r1.iter().enumerate() {
            assert_eq!(hdr.status, StatusCode::Ok);
            assert_eq!(hdr.stream_id, (idx + 1) as u64);
            let val = BinReader::new(body).read_i64().unwrap();
            assert_eq!(val, (idx + 1) as i64);
        }

        // 2. CounterAdd i64 delta-coalescing overflow boundary check:
        //    +i64::MAX / 2, +i64::MAX / 2, +10 -> sum overflows i64 so WAL must split cleanly!
        let half = i64::MAX / 2;
        let overflow_deltas = [half, -half, half, -half, 5];
        let mut f_ov = Vec::new();
        for (i, &d) in overflow_deltas.iter().enumerate() {
            let mut w = BinWriter::with_capacity(16);
            w.write_u64(cnt_id);
            w.write_i64(d);
            f_ov.push((
                Opcode::CounterAdd,
                FLAG_DURABLE,
                100 + i as u64,
                w.into_vec(),
            ));
        }
        let r_ov = send_raw_burst(srv.bound_addr(), &f_ov);
        let mut expected = 16i64;
        for (i, (hdr, body)) in r_ov.iter().enumerate() {
            assert_eq!(hdr.status, StatusCode::Ok);
            expected += overflow_deltas[i];
            assert_eq!(BinReader::new(body).read_i64().unwrap(), expected);
        }
        assert_eq!(expected, 21);

        // 3. Interleaved multi-object durable burst WITH mid-burst errors (BoundViolated,
        //    NotFound, KindMismatch) preserving exact per-frame stream ordering!
        let mk_cadd = |oid: u64, delta: i64| {
            let mut w = BinWriter::with_capacity(16);
            w.write_u64(oid);
            w.write_i64(delta);
            w.into_vec()
        };
        let mk_dput = |oid: u64, k: &[u8], v: &[u8]| {
            let mut w = BinWriter::with_capacity(32);
            w.write_u64(oid);
            w.write_u32(1);
            w.write_bytes(k);
            w.write_bytes(v);
            w.into_vec()
        };
        let mk_ddel = |oid: u64, k: &[u8]| {
            let mut w = BinWriter::with_capacity(24);
            w.write_u64(oid);
            w.write_u32(1);
            w.write_bytes(k);
            w.into_vec()
        };
        let mk_rappend = |oid: u64, item: &[u8]| {
            let mut w = BinWriter::with_capacity(24);
            w.write_u64(oid);
            w.write_u32(1);
            w.write_bytes(item);
            w.into_vec()
        };
        let mk_qput = |oid: u64, item: &[u8]| {
            let mut w = BinWriter::with_capacity(32);
            w.write_u64(oid);
            w.write_u64(0); // max_wait_ms
            w.write_u32(1);
            w.write_bytes(item);
            w.into_vec()
        };

        let mixed = vec![
            (Opcode::CounterAdd, FLAG_DURABLE, 201, mk_cadd(cnt_id, 4)), // Ok(25)
            (
                Opcode::DictPut,
                FLAG_DURABLE,
                202,
                mk_dput(dict_id, b"keep", b"val-1"),
            ), // Ok
            (
                Opcode::DictPut,
                FLAG_DURABLE,
                203,
                mk_dput(dict_id, b"drop-me", b"tmp"),
            ), // Ok
            (
                Opcode::DictDelete,
                FLAG_DURABLE,
                204,
                mk_ddel(dict_id, b"drop-me"),
            ), // Ok(deleted=1)
            (
                Opcode::CounterAdd,
                FLAG_DURABLE,
                205,
                mk_cadd(bounded_id, 10),
            ), // Err(BoundViolated)
            (Opcode::CounterAdd, FLAG_DURABLE, 206, mk_cadd(999_999, 1)), // Err(NotFound)
            (
                Opcode::DictPut,
                FLAG_DURABLE,
                207,
                mk_dput(cnt_id, b"wrong", b"kind"),
            ), // Err(KindMismatch)
            (
                Opcode::RingAppend,
                FLAG_DURABLE,
                208,
                mk_rappend(ring_id, b"burst-ring-0"),
            ), // Ok
            (
                Opcode::QueuePut,
                FLAG_DURABLE,
                209,
                mk_qput(queue_id, b"burst-q-0"),
            ), // Ok
            (Opcode::CounterAdd, FLAG_DURABLE, 210, mk_cadd(cnt_id, 7)), // Ok(32)
        ];
        let r_mix = send_raw_burst(srv.bound_addr(), &mixed);
        assert_eq!(r_mix[0].0.status, StatusCode::Ok);
        assert_eq!(r_mix[0].0.stream_id, 201);
        assert_eq!(BinReader::new(&r_mix[0].1).read_i64().unwrap(), 25);

        assert_eq!(r_mix[1].0.status, StatusCode::Ok);
        assert_eq!(r_mix[2].0.status, StatusCode::Ok);
        assert_eq!(r_mix[3].0.status, StatusCode::Ok);
        assert_eq!(BinReader::new(&r_mix[3].1).read_u32().unwrap(), 1);

        assert_eq!(r_mix[4].0.status, StatusCode::BoundViolated);
        assert_eq!(r_mix[4].0.stream_id, 205);
        assert_eq!(r_mix[5].0.status, StatusCode::NotFound);
        assert_eq!(r_mix[5].0.stream_id, 206);
        assert_eq!(r_mix[6].0.status, StatusCode::KindMismatch);
        assert_eq!(r_mix[6].0.stream_id, 207);

        assert_eq!(r_mix[7].0.status, StatusCode::Ok);
        assert_eq!(r_mix[8].0.status, StatusCode::Ok);
        assert_eq!(r_mix[9].0.status, StatusCode::Ok);
        assert_eq!(r_mix[9].0.stream_id, 210);
        assert_eq!(BinReader::new(&r_mix[9].1).read_i64().unwrap(), 32);

        srv.shutdown();
    }

    // 4. Crash recovery: reopen from WAL on disk and verify 100% of burst state survived!
    let log2 =
        Arc::new(LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap());
    let svc2 = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log2,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc2)
        .unwrap()
        .spawn();
    let mut c2 = DataClient::connect(srv2.bound_addr()).unwrap();

    assert_eq!(c2.counter_get(cnt_id, false).unwrap(), 32);
    assert_eq!(c2.counter_get(bounded_id, false).unwrap(), 0);
    let d_got = c2.dict_get(dict_id, &["keep", "drop-me"], false).unwrap();
    assert_eq!(d_got[0].as_ref().unwrap().value, b"val-1");
    assert!(d_got[1].is_none());
    let r_got = c2.ring_fetch(ring_id, "r", 0, 10, 0, 0).unwrap();
    assert_eq!(r_got.items.len(), 1);
    assert_eq!(r_got.items[0].payload, b"burst-ring-0");
    let q_got = c2.queue_get(queue_id, "w", 10, 0, 0, false).unwrap();
    assert_eq!(q_got.len(), 1);
    assert_eq!(q_got[0].payload, b"burst-q-0");
    srv2.shutdown();
}

#[test]
fn pipelined_durable_burst_mixed_sign_regional_counter_survives_restart() {
    use rvisor_infra_data::BoundAddress;
    use rvisor_infra_data::proto::{FLAG_DURABLE, FrameHeader, write_frame};
    use rvisor_protocol::LeaderTerm;
    use std::io::Read;
    use std::net::TcpStream;

    let tmp = TempDirGuard::new("durable-burst-pn");
    let wal_dir = tmp.path().join("wal");
    let open_svc = || {
        let log = Arc::new(
            LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        )
    };

    let svc = open_svc();
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();
    let cnt_id = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "pn", "c"))
        .unwrap()
        .object_id;

    let BoundAddress::Tcp(sa) = srv.bound_addr() else {
        panic!("expected TCP endpoint");
    };
    let mut stream = TcpStream::connect(sa).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let deltas = [5i64, -5, 5, -5, 3, 4, -1];
    let mut wire = Vec::new();
    for (i, d) in deltas.iter().enumerate() {
        let mut w = BinWriter::with_capacity(16);
        w.write_u64(cnt_id);
        w.write_i64(*d);
        let payload = w.into_vec();
        let hdr = FrameHeader::request(
            Opcode::CounterAdd,
            FLAG_DURABLE,
            i as u64 + 1,
            payload.len() as u32,
        );
        write_frame(&mut wire, &hdr, &payload).unwrap();
    }
    stream.write_all(&wire).unwrap();
    let mut reader = BufReader::new(stream);
    let mut hdr_buf = [0u8; 24];
    for _ in &deltas {
        reader.read_exact(&mut hdr_buf).unwrap();
        let hdr = RawFrameHeader::decode(&hdr_buf).validate(true).unwrap();
        assert_eq!(hdr.status, StatusCode::Ok);
        let mut body = vec![0u8; hdr.payload_len as usize];
        reader.read_exact(&mut body).unwrap();
    }
    let live = svc.encode_snapshot(0, LeaderTerm(0)).unwrap();
    srv.shutdown();
    drop(c);
    drop(svc);

    let recovered = open_svc().encode_snapshot(0, LeaderTerm(0)).unwrap();
    assert_eq!(
        live, recovered,
        "regional counter totals differ after WAL replay"
    );
}

#[test]
fn pipelined_durable_burst_from_one_connection_shares_one_fdatasync() {
    use rvisor_infra_data::BoundAddress;
    use rvisor_infra_data::proto::{FLAG_DURABLE, FrameHeader, write_frame};
    use std::io::Read;
    use std::net::TcpStream;

    let tmp = TempDirGuard::new("burst-one-sync");
    let log = Arc::new(
        LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .spawn();
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();
    let mut object = |kind, name| {
        c.create_or_open(&CreateOrOpenReq::named(kind, "one-sync", name))
            .unwrap()
            .object_id
    };
    let cnt = object(ObjectKind::Counter, "c");
    let dict = object(ObjectKind::Dict, "d");

    let BoundAddress::Tcp(sa) = srv.bound_addr() else {
        panic!("expected tcp");
    };
    let mut stream = TcpStream::connect(sa).unwrap();
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    // The first burst also logs each object's creation; the later ones are the steady state.
    for round in 0..3 {
        let before = log.sync_count();
        let mut wire = Vec::new();
        for sid in 1..=16u64 {
            let mut w = BinWriter::with_capacity(32);
            let op = if sid % 2 == 0 {
                w.write_u64(cnt);
                w.write_i64(1);
                Opcode::CounterAdd
            } else {
                w.write_u64(dict);
                w.write_u32(1);
                w.write_bytes(format!("k{sid}").as_bytes());
                w.write_bytes(b"v");
                Opcode::DictPut
            };
            let hdr = FrameHeader::request(op, FLAG_DURABLE, sid, w.len() as u32);
            write_frame(&mut wire, &hdr, w.as_slice()).unwrap();
        }
        stream.write_all(&wire).unwrap();
        let mut hdr_buf = [0u8; 24];
        for sid in 1..=16u64 {
            reader.read_exact(&mut hdr_buf).unwrap();
            let hdr = RawFrameHeader::decode(&hdr_buf).validate(true).unwrap();
            assert_eq!((hdr.stream_id, hdr.status), (sid, StatusCode::Ok));
            let mut body = vec![0u8; hdr.payload_len as usize];
            reader.read_exact(&mut body).unwrap();
        }
        if round > 0 {
            assert_eq!(log.sync_count() - before, 1, "burst {round}");
        }
    }
}

#[test]
fn pipelined_durable_burst_wal_failure_no_mutation_b3_b4() {
    use rvisor_infra_data::proto::{FLAG_DURABLE, FrameHeader, write_frame};
    use std::io::Read;
    use std::net::TcpStream;
    use std::sync::atomic::AtomicBool;

    struct FailBurstLog {
        inner: LocalWalDataLog,
        fail: AtomicBool,
    }

    impl DataLog for FailBurstLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected burst WAL failure".into()));
            }
            self.inner.append(payload)
        }
        fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected burst WAL failure".into()));
            }
            self.inner.append_enqueue(payload)
        }
        fn append_batch_enqueue(
            &self,
            payloads: &[Vec<u8>],
        ) -> Result<(Vec<u64>, u64), rvisor_infra_data::BatchEnqueueError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(rvisor_infra_data::BatchEnqueueError::all(DataError::Io(
                    "injected burst WAL batch failure".into(),
                )));
            }
            self.inner.append_batch_enqueue(payloads)
        }
        fn wait_synced(&self, tok: u64) -> Result<(), DataError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected burst wait_synced failure".into()));
            }
            self.inner.wait_synced(tok)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(DataError::Io("injected burst WAL batch failure".into()));
            }
            self.inner.append_batch(payloads)
        }
        fn replay_from(
            &self,
            from_index: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.inner.replay_from(from_index)
        }
        fn leader_term(&self) -> rvisor_protocol::LeaderTerm {
            self.inner.leader_term()
        }
        fn advance_leader_term(
            &self,
            term: rvisor_protocol::LeaderTerm,
        ) -> Result<rvisor_protocol::LeaderTerm, DataError> {
            self.inner.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.inner.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.inner.flush()
        }
    }

    let tmp = TempDirGuard::new("burst-wal-fail");
    let log = Arc::new(FailBurstLog {
        inner: LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        fail: AtomicBool::new(false),
    });
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .spawn();
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();
    let cnt = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "bf", "c"))
        .unwrap();
    let dict = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bf", "d"))
        .unwrap();

    // Arm WAL failure BEFORE pipelined durable burst of 6 frames!
    log.fail.store(true, Ordering::SeqCst);

    let rvisor_infra_data::BoundAddress::Tcp(sa) = srv.bound_addr() else {
        panic!("expected tcp");
    };
    let mut stream = TcpStream::connect(sa).unwrap();
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut wire = Vec::new();
    for i in 1..=4u64 {
        let mut w = BinWriter::with_capacity(16);
        w.write_u64(cnt.object_id);
        w.write_i64(10);
        let hdr = FrameHeader::request(Opcode::CounterAdd, FLAG_DURABLE, i, w.len() as u32);
        write_frame(&mut wire, &hdr, w.as_slice()).unwrap();
    }
    for i in 5..=6u64 {
        let mut w = BinWriter::with_capacity(32);
        w.write_u64(dict.object_id);
        w.write_u32(1);
        w.write_bytes(format!("k{i}").as_bytes());
        w.write_bytes(b"should-not-apply");
        let hdr = FrameHeader::request(Opcode::DictPut, FLAG_DURABLE, i, w.len() as u32);
        write_frame(&mut wire, &hdr, w.as_slice()).unwrap();
    }
    stream.write_all(&wire).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut hdr_buf = [0u8; 24];
    for expected_sid in 1..=6u64 {
        reader.read_exact(&mut hdr_buf).unwrap();
        let raw = RawFrameHeader::decode(&hdr_buf);
        let hdr = raw.validate(true).unwrap();
        let mut body = vec![0u8; hdr.payload_len as usize];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(hdr.stream_id, expected_sid);
        assert_eq!(
            hdr.status,
            StatusCode::InternalError,
            "every frame in failed WAL burst MUST return InternalError (no false Ok)"
        );
    }

    // The log refused every frame before writing it, so state is unmutated now and after a
    // restart. A sync that fails after the write is covered by `service::tests`.
    assert_eq!(c.counter_get(cnt.object_id, false).unwrap(), 0);
    let d_got = c.dict_get(dict.object_id, &["k5", "k6"], false).unwrap();
    assert!(d_got[0].is_none() && d_got[1].is_none());

    // Disarm WAL failure -> subsequent ops succeed cleanly from unmutated state!
    log.fail.store(false, Ordering::SeqCst);
    assert_eq!(c.counter_add(cnt.object_id, 7, true).unwrap(), 7);
    srv.shutdown();
}

#[test]
fn zero_copy_inline_ring_wal_recovery_and_compaction() {
    let tmp = TempDirGuard::new("ring-inline-wal");
    let wal_dir = tmp.path().join("wal");
    let blob_dir = tmp.path().join("blobs");

    let ring_id;
    let big_payload = vec![0xABu8; 128 * 1024]; // > 64 KiB spill threshold -> WAL_CMD_RING_APPEND
    let compact_idx;
    {
        let log = Arc::new(
            LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::clone(&log) as Arc<dyn DataLog>,
                store,
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .unwrap()
            .spawn();
        let mut c = DataClient::connect(srv.bound_addr()).unwrap();
        ring_id = c
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "zc", "r"))
            .unwrap()
            .object_id;

        // Batch 1: pure inline payloads -> hits zero-copy WAL_CMD_RING_APPEND_INLINE fast path.
        let r1 = c
            .ring_append_batch(ring_id, &[b"inline-0", b"inline-1"], true)
            .unwrap();
        assert_eq!((r1.first_seq, r1.last_seq), (0, 1));

        // Batch 2: includes spilled > 64 KiB blob -> hits WAL_CMD_RING_APPEND path.
        let r2 = c
            .ring_append_batch(ring_id, &[big_payload.as_slice(), b"after-big"], true)
            .unwrap();
        assert_eq!((r2.first_seq, r2.last_seq), (2, 3));

        // Verify replay_from reads back disk-only WAL entries accurately before compaction.
        let replayed = log.replay_from(1).unwrap();
        assert!(replayed.len() >= 3);

        // Compact only after preserving object creation? Compacting up to 0 is a no-op; verify
        // real compaction on a secondary entry then append more inline records afterwards.
        compact_idx = log.last_index();
        assert!(compact_idx >= 3);

        // Batch 3: another inline batch after spilled batch.
        let r3 = c
            .ring_append_batch(ring_id, &[b"inline-tail-a", b"inline-tail-b"], true)
            .unwrap();
        assert_eq!((r3.first_seq, r3.last_seq), (4, 5));
        srv.shutdown();
    }

    // Reopen from disk WAL + blob store and verify all 6 items recovered identically!
    let log2 =
        Arc::new(LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap());
    let store2 = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let svc2 = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log2) as Arc<dyn DataLog>,
            store2,
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc2)
        .unwrap()
        .spawn();
    let mut c2 = DataClient::connect(srv2.bound_addr()).unwrap();
    let fetched = c2
        .ring_fetch(ring_id, "verify", 0, 10, 4 * 1024 * 1024, 0)
        .unwrap();
    assert_eq!(fetched.items.len(), 6);
    assert_eq!(fetched.items[0].payload, b"inline-0");
    assert_eq!(fetched.items[1].payload, b"inline-1");
    assert_eq!(fetched.items[2].payload, big_payload);
    assert_eq!(fetched.items[3].payload, b"after-big");
    assert_eq!(fetched.items[4].payload, b"inline-tail-a");
    assert_eq!(fetched.items[5].payload, b"inline-tail-b");

    // Also verify disk-backed WAL compaction rewrites remaining tail cleanly and survives reopen!
    log2.compact_up_to(compact_idx).unwrap();
    let tail_entries = log2.replay_from(1).unwrap();
    assert_eq!(tail_entries.len(), 1);
    assert_eq!(tail_entries[0].index, compact_idx + 1);
    srv2.shutdown();

    let log3 = LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    let tail_after_reopen = log3.replay_from(1).unwrap();
    assert_eq!(tail_after_reopen.len(), 1);
    assert_eq!(tail_after_reopen[0].index, compact_idx + 1);
}

/// `Draining` means the server is going away: a lock deleted under a waiting acquire answers
/// `Cancelled` instead.
#[test]
fn a_lock_closed_under_a_waiting_acquire_is_cancelled_not_draining() {
    use rvisor_infra_data::lock::LockObject;
    use std::sync::atomic::AtomicBool;

    let clock = Arc::new(ManualClock::new(1_000));
    let wait_on_closed = |shutdown: bool| {
        let flag = Arc::new(AtomicBool::new(false));
        let lock = Arc::new(LockObject::new(ObjectKind::Lock, 10_000));
        lock.acquire(
            "h1",
            LockMode::Exclusive,
            10_000,
            0,
            clock.as_ref(),
            &flag,
            None,
        )
        .unwrap();
        let waiter = {
            let (lock, clock, flag) = (Arc::clone(&lock), Arc::clone(&clock), Arc::clone(&flag));
            thread::spawn(move || {
                lock.acquire(
                    "h2",
                    LockMode::Exclusive,
                    10_000,
                    5_000,
                    clock.as_ref(),
                    &flag,
                    None,
                )
            })
        };
        thread::sleep(Duration::from_millis(40));
        flag.store(shutdown, Ordering::SeqCst);
        lock.close_and_wake();
        waiter.join().unwrap().unwrap_err().status_code()
    };
    assert_eq!(wait_on_closed(false), StatusCode::Cancelled);
    assert_eq!(wait_on_closed(true), StatusCode::Draining);
}

#[test]
fn queue_stats_reports_the_oldest_queued_age() {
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
    let (_srv, mut c) = serve_and_connect(svc);
    let age_ms = |c: &mut DataClient, id: u64| {
        c.queue_stats(id)
            .expect("stats")
            .oldest_queued_age
            .map(|age| age.as_millis())
    };

    // Single-reader fast path: messages are never in flight, the age follows the head.
    let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "age", "single");
    req.obj_flags = OBJ_FLAG_SINGLE_READER;
    let sq = c.create_or_open(&req).unwrap().object_id;
    assert_eq!(age_ms(&mut c, sq), None);
    c.queue_put_batch(sq, &["a"], false).unwrap();
    clock.advance_ms(300);
    c.queue_put_batch(sq, &["b"], true).unwrap();
    clock.advance_ms(200);
    assert_eq!(age_ms(&mut c, sq), Some(500));
    assert_eq!(c.queue_get(sq, "solo", 1, 0, 0, false).unwrap().len(), 1);
    assert_eq!(age_ms(&mut c, sq), Some(200));
    assert_eq!(c.queue_get(sq, "solo", 1, 0, 0, false).unwrap().len(), 1);
    assert_eq!(age_ms(&mut c, sq), None);

    // Multi-reader: no age while everything is in flight; a redelivered message has waited
    // since it was first put, whether a nack or its visibility timeout brought it back.
    let mq = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "age", "multi"))
        .unwrap()
        .object_id;
    c.queue_put_batch(mq, &["j1"], false).unwrap();
    clock.advance_ms(100);
    c.queue_put_batch(mq, &["j2"], false).unwrap();
    clock.advance_ms(100);
    let d1 = c.queue_get(mq, "c1", 1, 0, 500, false).unwrap();
    let d2 = c.queue_get(mq, "c2", 1, 0, 500, false).unwrap();
    assert_eq!(
        (d1[0].payload.as_slice(), d2[0].payload.as_slice()),
        (&b"j1"[..], &b"j2"[..])
    );
    let st = c.queue_stats(mq).unwrap();
    assert_eq!(
        (st.queued, st.in_flight, st.oldest_queued_age),
        (0, 2, None)
    );

    assert_eq!(c.queue_nack(mq, &[d2[0].delivery_id]).unwrap(), 1);
    assert_eq!(age_ms(&mut c, mq), Some(100));
    clock.advance_ms(500);
    let st = c.queue_stats(mq).unwrap();
    assert_eq!((st.queued, st.in_flight, st.total_redelivered), (2, 0, 2));
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(700)));

    // `0x0205` (`QueueStats`) was removed in RVDT v2 and is rejected as an unknown opcode.
    let hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: 0,
        opcode: 0x0205,
        status: 0,
        stream_id: 9,
        payload_len: 8,
    };
    let mut raw = hdr.encode().to_vec();
    raw.extend_from_slice(&mq.to_le_bytes());
    c.write_raw_bytes(&raw)
        .expect("write removed QueueStats opcode");
    let (resp_hdr, _) = c
        .read_raw_unvalidated()
        .expect("read removed QueueStats reply")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, StatusCode::InvalidFrame as u16);
}

#[test]
fn queue_oldest_age_is_measured_from_wal_replay_after_a_restart() {
    let tmp = TempDirGuard::new("queue-age-restart");
    let clock = Arc::new(ManualClock::new(10_000));
    let open = || {
        let log =
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        let svc = DataService::open(
            DataServiceConfig::default(),
            Arc::new(log),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap();
        serve_and_connect(Arc::new(svc))
    };
    let req = CreateOrOpenReq::named(ObjectKind::Queue, "age", "restart");
    {
        let (_srv, mut c) = open();
        let q = c.create_or_open(&req).unwrap().object_id;
        c.queue_put_batch(q, &["j1", "j2"], true).unwrap();
        clock.advance_ms(5_000);
        assert_eq!(
            c.queue_stats(q).unwrap().oldest_queued_age,
            Some(Duration::from_millis(5_000))
        );
    }

    clock.advance_ms(1_000);
    let (_srv, mut c) = open();
    let q = c.create_or_open(&req).unwrap().object_id;
    let st = c.queue_stats(q).unwrap();
    assert_eq!((st.queued, st.oldest_queued_age), (2, Some(Duration::ZERO)));
    clock.advance_ms(250);
    assert_eq!(
        c.queue_stats(q).unwrap().oldest_queued_age,
        Some(Duration::from_millis(250))
    );
}

#[test]
fn queue_max_wait_expired_messages_never_delivered_on_any_get_path() {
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
    let (_srv, mut c) = serve_and_connect(svc);

    // Cover all three get paths (single-reader fast path, auto-ack, visibility lease), both
    // non-durable and durable.
    for &(label, single_reader, auto_ack, durable) in &[
        ("single-mem", true, false, false),
        ("single-dur", true, false, true),
        ("auto-mem", false, true, false),
        ("auto-dur", false, true, true),
        ("vis-mem", false, false, false),
        ("vis-dur", false, false, true),
    ] {
        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "max-wait", label);
        if single_reader {
            req.obj_flags = OBJ_FLAG_SINGLE_READER;
        }
        req.durable_default = durable;
        let q = c.create_or_open(&req).unwrap().object_id;

        c.queue_put_batch_with_max_wait(q, &["expired-1", "expired-2"], 100, durable)
            .unwrap();
        clock.advance_ms(50);
        c.queue_put_batch_with_max_wait(q, &["alive"], 500, durable)
            .unwrap();

        // Advance past the 100ms wait without running any tick: QueueGet must judge expiry on
        // demand and deliver only "alive".
        clock.advance_ms(50);
        let got = c.queue_get(q, "consumer", 10, 0, 500, auto_ack).unwrap();
        assert_eq!(got.len(), 1, "case {label}");
        assert_eq!(got[0].payload, b"alive", "case {label}");
        if single_reader || auto_ack {
            assert_eq!(got[0].delivery_id, 0, "case {label}");
        } else {
            assert_ne!(got[0].delivery_id, 0, "case {label}");
        }

        let st = c.queue_stats(q).unwrap();
        assert_eq!(st.queued, 0, "case {label}");
        assert_eq!(st.total_expired, 2, "case {label}");
        assert_eq!(st.total_enqueued, 3, "case {label}");
    }
}

#[test]
fn queue_max_wait_out_of_order_expiry_stats_backlog_and_no_limit() {
    let clock = Arc::new(ManualClock::new(20_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .expect("open"),
    );
    let (_srv, mut c) = serve_and_connect(svc);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "max-wait",
            "out-of-order",
        ))
        .unwrap()
        .object_id;

    // Put with different waits out of expiry order, plus max_wait_ms == 0 (never expires).
    assert_eq!(
        c.queue_put_batch_with_max_wait(q, &["a"], 500, false)
            .unwrap()
            .backlog,
        1
    ); // expires 20_500
    clock.advance_ms(10); // t=20_010
    assert_eq!(
        c.queue_put_batch_with_max_wait(q, &["b"], 90, false)
            .unwrap()
            .backlog,
        2
    ); // expires 20_100
    clock.advance_ms(10); // t=20_020
    assert_eq!(
        c.queue_put_batch_with_max_wait(q, &["forever"], 0, false)
            .unwrap()
            .backlog,
        3
    ); // never expires
    clock.advance_ms(10); // t=20_030
    assert_eq!(
        c.queue_put_batch_with_max_wait(q, &["d"], 170, false)
            .unwrap()
            .backlog,
        4
    ); // expires 20_200

    // At t=20_100: only b expires (in the middle of ready).
    clock.set_ms(20_100);
    let st = c.queue_stats(q).unwrap();
    assert_eq!(
        (st.queued, st.total_expired, st.oldest_queued_age),
        (3, 1, Some(Duration::from_millis(100)))
    );

    // At t=20_200: d expires; putting "e" returns backlog excluding b and d.
    clock.set_ms(20_200);
    let put_e = c
        .queue_put_batch_with_max_wait(q, &["e"], 0, false)
        .unwrap();
    assert_eq!(put_e.backlog, 3); // live: a, forever, e
    let st = c.queue_stats(q).unwrap();
    assert_eq!(
        (st.queued, st.total_expired, st.oldest_queued_age),
        (3, 2, Some(Duration::from_millis(200)))
    );

    // Advance far in the future (1 hour): a expires, but max_wait_ms == 0 messages survive.
    clock.advance_ms(3_600_000);
    let st = c.queue_stats(q).unwrap();
    assert_eq!(st.queued, 2);
    assert_eq!(st.total_expired, 3);
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(3_600_180)));

    let got = c.queue_get(q, "c", 10, 0, 500, true).unwrap();
    let payloads: Vec<&[u8]> = got.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(payloads, vec![b"forever".as_slice(), b"e".as_slice()]);
}

#[test]
fn queue_max_wait_in_flight_ack_vs_nack_and_visibility_timeout() {
    let clock = Arc::new(ManualClock::new(30_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .expect("open"),
    );
    let (_srv, mut c) = serve_and_connect(svc);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "max-wait",
            "inflight",
        ))
        .unwrap()
        .object_id;

    c.queue_put_batch_with_max_wait(q, &["ack-me", "nack-me", "timeout-me"], 100, false)
        .unwrap();
    c.queue_put_batch_with_max_wait(q, &["long-wait"], 5_000, false)
        .unwrap();

    let got = c.queue_get(q, "c1", 4, 0, 500, false).unwrap();
    assert_eq!(got.len(), 4);

    // Advance past the 100ms max_wait_ms, still within the 500ms visibility lease.
    clock.advance_ms(200);

    // An in-flight message is not recalled: ack still acks it.
    assert_eq!(c.queue_ack(q, &[got[0].delivery_id], false).unwrap(), 1);

    // Nack after expiry drops the message and counts total_expired, NOT total_redelivered.
    assert_eq!(c.queue_nack(q, &[got[1].delivery_id]).unwrap(), 0);
    let st = c.queue_stats(q).unwrap();
    assert_eq!(
        (
            st.queued,
            st.in_flight,
            st.total_acked,
            st.total_redelivered,
            st.total_expired
        ),
        (0, 2, 1, 0, 1)
    );

    // Advance past the 500ms visibility timeout: "timeout-me" drops into total_expired, while
    // "long-wait" is redelivered.
    clock.advance_ms(400);
    let st = c.queue_stats(q).unwrap();
    assert_eq!(
        (
            st.queued,
            st.in_flight,
            st.total_acked,
            st.total_redelivered,
            st.total_expired
        ),
        (1, 0, 1, 1, 2)
    );
    let redelivered = c.queue_get(q, "c2", 10, 0, 500, false).unwrap();
    assert_eq!(redelivered.len(), 1);
    assert_eq!(redelivered[0].payload, b"long-wait");
    assert_eq!(redelivered[0].attempts, 2);
}

#[test]
fn queue_max_wait_durable_wal_restart_and_snapshot_restore() {
    let tmp = TempDirGuard::new("queue-max-wait-durable");
    let clock = Arc::new(ManualClock::new(40_000));
    let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "max-wait", "durable");
    req.durable_default = true;

    let snap_bytes: Vec<u8>;
    {
        let log =
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(log),
                Arc::new(MemoryStore::new()),
                clock.clone(),
            )
            .unwrap(),
        );
        let (_srv, mut c) = serve_and_connect(svc.clone());
        let q = c.create_or_open(&req).unwrap().object_id;

        // Put two short-lived messages (expire at 40_100), one medium (expire at 41_000), and one
        // unlimited message.
        c.queue_put_batch_with_max_wait(q, &["short-1", "short-2"], 100, true)
            .unwrap();
        c.queue_put_batch_with_max_wait(q, &["medium"], 1_000, true)
            .unwrap();
        c.queue_put_batch_with_max_wait(q, &["unlimited"], 0, true)
            .unwrap();

        // Advance past short expiry and tick so WAL_CMD_QUEUE_EXPIRE_SEQS commits.
        clock.set_ms(40_200);
        svc.tick_reaper();
        let st = c.queue_stats(q).unwrap();
        assert_eq!((st.queued, st.total_expired), (2, 2));

        snap_bytes = svc
            .encode_snapshot(10, rvisor_protocol::LeaderTerm(1))
            .expect("encode RVDS v3 snapshot");
    }

    // 1. Restart from WAL on disk at t=40_000 (BEFORE short-1/short-2's 40_100 expiry):
    //    short-1/short-2 must ALREADY be gone from WAL_CMD_QUEUE_EXPIRE_SEQS written by
    //    tick_reaper (not re-expired by clock), and "medium" still expires at 41_000.
    {
        clock.set_ms(40_000);
        let log =
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(log),
                Arc::new(MemoryStore::new()),
                clock.clone(),
            )
            .unwrap(),
        );
        let (_srv, mut c) = serve_and_connect(svc);
        let q = c.create_or_open(&req).unwrap().object_id;
        let st = c.queue_stats(q).unwrap();
        assert_eq!((st.queued, st.total_expired), (2, 2));

        clock.set_ms(40_500);
        let st = c.queue_stats(q).unwrap();
        assert_eq!((st.queued, st.total_expired), (2, 2));

        clock.set_ms(41_000);
        let st = c.queue_stats(q).unwrap();
        assert_eq!((st.queued, st.total_expired), (1, 3));
        let got = c.queue_get(q, "wal-c", 10, 0, 500, true).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload, b"unlimited");
    }

    // 2. Separately restore into a fresh service from the RVDS v3 snapshot at t=40_500 and verify
    //    the exact same behaviour (expired stay gone, medium expires at 41_000, counted once).
    {
        let snap_clock = Arc::new(ManualClock::new(40_500));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                snap_clock.clone(),
            )
            .unwrap(),
        );
        svc.restore_snapshot(&snap_bytes)
            .expect("restore RVDS v3 snapshot");
        let (_srv, mut c) = serve_and_connect(svc);
        let q = c.create_or_open(&req).unwrap().object_id;
        let st = c.queue_stats(q).unwrap();
        assert_eq!((st.queued, st.total_expired), (2, 2));

        snap_clock.set_ms(41_000);
        let st = c.queue_stats(q).unwrap();
        assert_eq!((st.queued, st.total_expired), (1, 3));
        let got = c.queue_get(q, "snap-c", 10, 0, 500, true).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload, b"unlimited");
    }
}

#[test]
fn queue_max_wait_rejects_v1_hello_old_snapshot_and_retired_wal_cmd() {
    // 1. Version 1 Hello is refused at Hello.
    let clock = Arc::new(ManualClock::new(50_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap(),
    );
    let (srv, _c) = serve_and_connect(svc.clone());
    let mut raw_c = DataClient::connect(srv.bound_addr()).expect("connect");
    let err = raw_c.hello_range(1, 1, "old-v1-client").unwrap_err();
    assert!(
        matches!(err, DataError::InvalidFrame(ref m) if m.contains("incompatible RVDT protocol version")),
        "expected v1 Hello refusal, got: {err:?}"
    );
    drop(raw_c);

    // 2. Old-layout snapshots (v1 and v2) are refused with a clear error.
    let valid_snap = svc
        .encode_snapshot(1, rvisor_protocol::LeaderTerm(1))
        .expect("encode v3");
    for old_ver in [1u16, 2u16] {
        let mut tampered = valid_snap.clone();
        tampered[4..6].copy_from_slice(&old_ver.to_le_bytes());
        let body_len = tampered.len() - 4;
        let crc = rvisor_infra_data::util::crc32c(&tampered[..body_len]);
        tampered[body_len..].copy_from_slice(&crc.to_le_bytes());
        let err = svc.restore_snapshot(&tampered).unwrap_err();
        assert!(
            matches!(err, DataError::InvalidFrame(ref m) if m.contains("unsupported data snapshot version")),
            "expected old snapshot v{old_ver} refusal, got: {err:?}"
        );
    }

    // 3. Retired WAL_CMD_QUEUE_PUT (= 4) is refused on WAL replay with a clear error.
    let tmp = TempDirGuard::new("retired-wal-cmd-4");
    {
        let log =
            LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        let mut w = BinWriter::new();
        w.write_u8(4); // retired WAL_CMD_QUEUE_PUT
        w.write_u64(1);
        w.write_u64(0);
        w.write_u32(0);
        log.append(w.as_slice()).expect("append retired record");
    }
    let reopen_log =
        LocalWalDataLog::open(tmp.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    let err = match DataService::open(
        DataServiceConfig::default(),
        Arc::new(reopen_log),
        Arc::new(MemoryStore::new()),
        clock,
    ) {
        Ok(_) => panic!("expected retired WAL command 4 to fail open"),
        Err(err) => err,
    };
    assert!(
        matches!(err, DataError::InvalidFrame(ref m) if m.contains("unknown WAL command tag 4")),
        "expected retired WAL command 4 refusal, got: {err:?}"
    );
}

#[test]
fn lock_wait_expiry_returns_lock_contended_for_all_lock_kinds() {
    use rvisor_infra_data::lock::LockObject;
    use std::sync::atomic::AtomicBool;

    let svc = Arc::new(DataService::in_memory());
    let (_srv, mut client) = serve_and_connect(svc);

    let send_raw_lock_acquire = |c: &mut DataClient,
                                 object_id: u64,
                                 holder_id: &str,
                                 mode: LockMode,
                                 ttl_ms: u64,
                                 wait_ms: u32|
     -> (RawFrameHeader, Vec<u8>) {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u8(mode as u8);
        w.write_u64(ttl_ms);
        w.write_u32(wait_ms);
        c.send_pipelined(Opcode::LockAcquire, 0, w.as_slice())
            .expect("send raw LockAcquire");
        c.flush().expect("flush raw LockAcquire");
        c.read_raw_unvalidated()
            .expect("read raw LockAcquire reply")
            .expect("expected raw reply frame")
    };

    // 1. Exclusive Lock
    let lk = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "wait-status",
            "exclusive",
        ))
        .unwrap();
    let g_lk = client
        .lock_acquire(lk.object_id, "holder-1", LockMode::Exclusive, 60_000, 0)
        .unwrap();
    let err = client
        .lock_acquire(lk.object_id, "waiter-1", LockMode::Exclusive, 60_000, 25)
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::LockContended);
    assert!(!err.outcome_unknown());
    assert!(
        matches!(
            err,
            DataError::LockContended {
                current_token,
                expires_at_ms,
                ..
            } if current_token == g_lk.fencing_token && expires_at_ms == g_lk.expires_at_ms
        ),
        "expected LockContended for Lock wait expiry, got {err:?}"
    );
    let (raw_hdr, raw_body) = send_raw_lock_acquire(
        &mut client,
        lk.object_id,
        "waiter-raw",
        LockMode::Exclusive,
        60_000,
        20,
    );
    assert_eq!(raw_hdr.status, StatusCode::LockContended as u16);
    assert!(matches!(
        decode_error_payload(StatusCode::LockContended, &raw_body),
        DataError::LockContended { current_token, .. } if current_token == g_lk.fencing_token
    ));
    assert_eq!(
        client
            .lock_check(lk.object_id, "holder-1", g_lk.fencing_token)
            .unwrap()
            .fencing_token,
        g_lk.fencing_token
    );

    // 2. Reentrant RLock (both Reentrant and Exclusive modes)
    let rlk = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            "wait-status",
            "reentrant",
        ))
        .unwrap();
    let g_rlk = client
        .lock_acquire(rlk.object_id, "r-holder", LockMode::Reentrant, 60_000, 0)
        .unwrap();
    for mode in [LockMode::Reentrant, LockMode::Exclusive] {
        let err = client
            .lock_acquire(rlk.object_id, "r-waiter", mode, 60_000, 25)
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::LockContended);
        assert!(!err.outcome_unknown());
        assert!(
            matches!(
                err,
                DataError::LockContended { current_token, .. }
                    if current_token == g_rlk.fencing_token
            ),
            "expected LockContended for RLock ({mode:?}) wait expiry, got {err:?}"
        );
    }
    let (raw_hdr, _) = send_raw_lock_acquire(
        &mut client,
        rlk.object_id,
        "r-waiter-raw",
        LockMode::Reentrant,
        60_000,
        20,
    );
    assert_eq!(raw_hdr.status, StatusCode::LockContended as u16);

    // 3. RWLock: Shared held -> Exclusive waiter expires; Exclusive held -> Shared & Exclusive waiters expire
    let rw = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RWLock,
            "wait-status",
            "rw",
        ))
        .unwrap();
    let g_shared = client
        .lock_acquire(rw.object_id, "reader-1", LockMode::Shared, 60_000, 0)
        .unwrap();
    let err = client
        .lock_acquire(rw.object_id, "writer-1", LockMode::Exclusive, 60_000, 25)
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::LockContended);
    assert!(!err.outcome_unknown());
    assert!(
        matches!(
            err,
            DataError::LockContended { current_token, .. }
                if current_token == g_shared.fencing_token
        ),
        "expected LockContended for RWLock Exclusive-vs-Shared wait expiry, got {err:?}"
    );
    let (raw_hdr, _) = send_raw_lock_acquire(
        &mut client,
        rw.object_id,
        "writer-raw",
        LockMode::Exclusive,
        60_000,
        20,
    );
    assert_eq!(raw_hdr.status, StatusCode::LockContended as u16);
    client
        .lock_release(rw.object_id, "reader-1", g_shared.fencing_token)
        .unwrap();

    let g_excl = client
        .lock_acquire(rw.object_id, "writer-2", LockMode::Exclusive, 60_000, 0)
        .unwrap();
    for (waiter, mode) in [
        ("reader-2", LockMode::Shared),
        ("writer-3", LockMode::Exclusive),
    ] {
        let err = client
            .lock_acquire(rw.object_id, waiter, mode, 60_000, 25)
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::LockContended);
        assert!(!err.outcome_unknown());
        assert!(
            matches!(
                err,
                DataError::LockContended { current_token, .. }
                    if current_token == g_excl.fencing_token
            ),
            "expected LockContended for RWLock {mode:?}-vs-Exclusive wait expiry, got {err:?}"
        );
    }
    let (raw_hdr, _) = send_raw_lock_acquire(
        &mut client,
        rw.object_id,
        "reader-raw",
        LockMode::Shared,
        60_000,
        20,
    );
    assert_eq!(raw_hdr.status, StatusCode::LockContended as u16);

    // 4. Direct LockObject::acquire path for Lock, RLock, and RWLock
    let clock = ManualClock::new(10_000);
    let shutdown = AtomicBool::new(false);
    for (kind, hold_mode, wait_mode) in [
        (ObjectKind::Lock, LockMode::Exclusive, LockMode::Exclusive),
        (ObjectKind::RLock, LockMode::Reentrant, LockMode::Reentrant),
        (ObjectKind::RWLock, LockMode::Shared, LockMode::Exclusive),
        (ObjectKind::RWLock, LockMode::Exclusive, LockMode::Shared),
    ] {
        let obj = LockObject::new(kind, 60_000);
        let held = obj
            .acquire("h1", hold_mode, 60_000, 0, &clock, &shutdown, None)
            .unwrap();
        let err = obj
            .acquire("h2", wait_mode, 60_000, 25, &clock, &shutdown, None)
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::LockContended);
        assert!(!err.outcome_unknown());
        assert!(
            matches!(
                err,
                DataError::LockContended { current_token, .. }
                    if current_token == held.fencing_token
            ),
            "expected LockContended from LockObject::acquire({kind:?}, {wait_mode:?}), got {err:?}"
        );
    }
}

fn walk_dict_scan(
    client: &mut DataClient,
    object_id: u64,
    prefix: &[u8],
    limit: u32,
    preview_bytes: u32,
    stale_ok: bool,
) -> (Vec<DictScanEntry>, u64, u64, usize) {
    let mut all = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    let mut pages = 0usize;
    let last_ver;
    let last_live;
    loop {
        let page = client
            .dict_scan(
                object_id,
                prefix,
                after.as_deref(),
                limit,
                preview_bytes,
                stale_ok,
            )
            .expect("dict_scan");
        pages += 1;
        for entry in &page.entries {
            if let Some(prev) = all.last().map(|e: &DictScanEntry| e.key.as_slice()) {
                assert!(
                    entry.key.as_slice() > prev,
                    "keys not strictly ascending: {:?} <= {:?}",
                    entry.key,
                    prev
                );
            }
            all.push(entry.clone());
        }
        if page.done {
            last_ver = page.dict_version;
            last_live = page.live_len;
            break;
        }
        let last = page
            .entries
            .last()
            .expect("non-done page must have at least one entry");
        after = Some(last.key.clone());
    }
    (all, last_ver, last_live, pages)
}

#[test]
fn dict_scan_walk_prefixes_versions_and_previews() {
    let (_handle, mut client) = spawn_in_memory_server();
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "scan", "main"))
        .unwrap();

    // Empty dict scan.
    let empty = client
        .dict_scan(dict.object_id, b"", None, 10, 64, false)
        .unwrap();
    assert!(empty.done);
    assert_eq!(empty.dict_version, 0);
    assert_eq!(empty.live_len, 0);
    assert!(empty.entries.is_empty());

    // Populate 2,400 keys across 4 prefixes with varied value lengths and distinct per-key versions.
    let prefixes = [b"alpha/".as_slice(), b"beta/", b"gamma/", b"delta/"];
    let mut expected: HashMap<Vec<u8>, (u64, Vec<u8>)> = HashMap::new();
    let mut final_version = 0u64;
    let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(60);
    for i in 0..2400u32 {
        let pref = prefixes[(i % 4) as usize];
        let mut key = Vec::with_capacity(pref.len() + 6);
        key.extend_from_slice(pref);
        key.extend_from_slice(format!("{:06}", i / 4).as_bytes());
        let val_len = match i % 6 {
            0 => 0,
            1 => 1,
            2 => 16,
            3 => 64,
            4 => 128,
            _ => 5000,
        };
        let fill = ((i % 251) as u8).wrapping_add(1);
        let mut val = vec![fill; val_len];
        if val_len >= 4 {
            val[..4].copy_from_slice(&i.to_be_bytes());
        }
        batch.push((key, val));
        if batch.len() == 60 {
            let (ver, written) = client.dict_put(dict.object_id, &batch, false).unwrap();
            assert_eq!(written, 60);
            final_version = ver;
            for (k, v) in batch.drain(..) {
                expected.insert(k, (ver, v));
            }
        }
    }
    assert_eq!(expected.len(), 2400);

    // Walk full dict and prefix subsets with multiple page sizes, including exact multiple (600 / 200).
    for &(prefix, page_size) in &[
        (b"".as_slice(), 37u32),
        (b"".as_slice(), 200u32),
        (b"beta/".as_slice(), 7u32),
        (b"beta/".as_slice(), 200u32),
        (b"delta/".as_slice(), 1u32),
        (b"zzz/".as_slice(), 10u32),
    ] {
        let mut exp_keys: Vec<Vec<u8>> = expected
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        exp_keys.sort();

        let (entries, ver, live_len, pages) =
            walk_dict_scan(&mut client, dict.object_id, prefix, page_size, 64, false);
        assert_eq!(ver, final_version);
        assert_eq!(live_len, 2400);
        let got_keys: Vec<Vec<u8>> = entries.iter().map(|e| e.key.clone()).collect();
        assert_eq!(got_keys, exp_keys);
        if prefix == b"beta/" && page_size == 200 {
            // 600 keys / 200 per page => exact 3 pages with done = true on page 3.
            assert_eq!(pages, 3);
        }
        for e in &entries {
            let (exp_ver, exp_val) = &expected[&e.key];
            assert_eq!(e.version, *exp_ver);
            assert_eq!(e.value_len, exp_val.len() as u64);
            let want_preview = &exp_val[..exp_val.len().min(64)];
            assert_eq!(e.preview.as_slice(), want_preview);
        }
    }

    // Verify preview_bytes = 0, smaller than, equal to, and larger than value length.
    let target_key = expected
        .iter()
        .find(|(_, (_, v))| v.len() == 64)
        .map(|(k, _)| k.clone())
        .unwrap();
    let (target_ver, target_val) = expected[&target_key].clone();
    // Cross-check per-key version against DictGet.
    let got = client
        .dict_get(dict.object_id, &[target_key.as_slice()], false)
        .unwrap();
    assert_eq!(got[0].as_ref().unwrap().version, target_ver);
    assert_eq!(got[0].as_ref().unwrap().value, target_val);

    for &(preview_bytes, expected_len) in &[(0u32, 0usize), (17, 17), (64, 64), (128, 64)] {
        let resp = client
            .dict_scan(dict.object_id, &target_key, None, 1, preview_bytes, false)
            .unwrap();
        assert_eq!(resp.entries.len(), 1);
        let e = &resp.entries[0];
        assert_eq!(e.key, target_key);
        assert_eq!(e.version, target_ver);
        assert_eq!(e.value_len, 64);
        assert_eq!(e.preview.len(), expected_len);
        assert_eq!(e.preview.as_slice(), &target_val[..expected_len]);
    }

    // Wrong kind and unknown object must match DictKeys errors.
    let ctr = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "scan", "c"))
        .unwrap();
    let keys_wrong = client
        .dict_keys(ctr.object_id, b"", 0, 10, false)
        .unwrap_err();
    let scan_wrong = client
        .dict_scan(ctr.object_id, b"", None, 10, 64, false)
        .unwrap_err();
    assert_eq!(keys_wrong.status_code(), StatusCode::KindMismatch);
    assert_eq!(scan_wrong.status_code(), StatusCode::KindMismatch);

    let keys_missing = client.dict_keys(999_999, b"", 0, 10, false).unwrap_err();
    let scan_missing = client
        .dict_scan(999_999, b"", None, 10, 64, false)
        .unwrap_err();
    assert_eq!(keys_missing.status_code(), StatusCode::NotFound);
    assert_eq!(scan_missing.status_code(), StatusCode::NotFound);
}

#[test]
fn dict_scan_limits_and_frame_size_truncation() {
    let (_handle, mut client) = spawn_in_memory_server();
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "scan-lim", "d"))
        .unwrap();

    // 250 keys with 6000-byte values (> MAX_DICT_SCAN_PREVIEW_BYTES = 4096).
    let val = vec![0xABu8; 6000];
    for i in 0..250u32 {
        let key = format!("k/{i:04}");
        client
            .dict_put(dict.object_id, &[(key.as_bytes(), val.as_slice())], false)
            .unwrap();
    }

    // limit = 0 -> server max (200), done = false.
    let p_zero = client
        .dict_scan(dict.object_id, b"", None, 0, 16, false)
        .unwrap();
    assert_eq!(p_zero.entries.len(), MAX_DICT_SCAN_LIMIT as usize);
    assert!(!p_zero.done);

    // limit > max -> clamped to 200; preview_bytes > max -> clamped to 4096.
    let p_over = client
        .dict_scan(
            dict.object_id,
            b"",
            None,
            MAX_DICT_SCAN_LIMIT + 500,
            MAX_DICT_SCAN_PREVIEW_BYTES + 2000,
            false,
        )
        .unwrap();
    assert_eq!(p_over.entries.len(), MAX_DICT_SCAN_LIMIT as usize);
    assert!(!p_over.done);
    for e in &p_over.entries {
        assert_eq!(e.value_len, 6000);
        assert_eq!(e.preview.len(), MAX_DICT_SCAN_PREVIEW_BYTES as usize);
        assert_eq!(
            e.preview.as_slice(),
            &val[..MAX_DICT_SCAN_PREVIEW_BYTES as usize]
        );
    }

    // Frame-size truncation: 90 keys of 200 KiB each (~18 MiB > 16 MiB MAX_DATA_FRAME_LEN).
    let big_dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "scan-lim", "big"))
        .unwrap();
    let mut expected_keys = Vec::with_capacity(90);
    for i in 0..90u32 {
        let mut key = vec![b'x'; 200 * 1024];
        key[0..4].copy_from_slice(&i.to_be_bytes());
        client
            .dict_put(
                big_dict.object_id,
                &[(key.as_slice(), b"val".as_slice())],
                false,
            )
            .unwrap();
        expected_keys.push(key);
    }

    let first = client
        .dict_scan(big_dict.object_id, b"", None, 200, 64, false)
        .unwrap();
    assert!(
        !first.done,
        "page exceeding MAX_DATA_FRAME_LEN must stop early with done = false"
    );
    assert!(!first.entries.is_empty() && first.entries.len() < 90);

    // Full walk still completes and returns all 90 keys in ascending order.
    let (all, _, live_len, pages) =
        walk_dict_scan(&mut client, big_dict.object_id, b"", 200, 64, false);
    assert!(pages >= 2);
    assert_eq!(live_len, 90);
    let got_keys: Vec<Vec<u8>> = all.into_iter().map(|e| e.key).collect();
    assert_eq!(got_keys, expected_keys);
}

#[test]
fn dict_scan_tombstones_and_global_forwarding() {
    // 1. Regional dict tombstones must never appear in DictScan.
    let (_handle, mut client) = spawn_in_memory_server();
    let reg = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "tomb", "reg"))
        .unwrap();
    let mut deleted = Vec::new();
    let mut live = Vec::new();
    for i in 0..100u32 {
        let k = format!("k/{i:03}").into_bytes();
        client
            .dict_put(
                reg.object_id,
                &[(k.as_slice(), b"live-val".as_slice())],
                false,
            )
            .unwrap();
        if i % 3 == 0 {
            deleted.push(k);
        } else {
            live.push(k);
        }
    }
    let (del_count, _) = client.dict_delete(reg.object_id, &deleted, false).unwrap();
    assert_eq!(del_count, deleted.len() as u32);

    let (entries, _, live_len, _) = walk_dict_scan(&mut client, reg.object_id, b"", 19, 32, false);
    assert_eq!(live_len, live.len() as u64);
    let got_keys: Vec<Vec<u8>> = entries.into_iter().map(|e| e.key).collect();
    assert_eq!(got_keys, live);

    // 2. Global dict (home + remote forwarding + stale_ok).
    let cfg_east = DataServiceConfig {
        region_id: 1,
        region_name: "us-east".into(),
        ..DataServiceConfig::default()
    };
    let svc_east = Arc::new(
        DataService::open(
            cfg_east,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv_east = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_east),
    )
    .unwrap()
    .spawn();

    let mut cfg_west = DataServiceConfig {
        region_id: 2,
        region_name: "eu-west".into(),
        ..DataServiceConfig::default()
    };
    cfg_west
        .remote_regions
        .insert("us-east".into(), srv_east.bound_addr().to_string());
    let svc_west = Arc::new(
        DataService::open(
            cfg_west,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv_west = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_west),
    )
    .unwrap()
    .spawn();

    let mut ce = DataClient::connect(srv_east.bound_addr()).unwrap();
    let mut cw = DataClient::connect(srv_west.bound_addr()).unwrap();

    let mut greq = CreateOrOpenReq::named(ObjectKind::Dict, "gscan", "cfg");
    greq.consistency = Consistency::Global;
    greq.home_region = "us-east".into();
    let ge = ce.create_or_open(&greq).unwrap();
    let gw = cw.create_or_open(&greq).unwrap();

    // Write via remote eu-west (forwarded to us-east and cached on eu-west).
    cw.dict_put(gw.object_id, &[("a", "v1"), ("b", "v1")], false)
        .unwrap();
    // Direct update and delete on home leader us-east.
    ce.dict_put(ge.object_id, &[("a", "v2"), ("c", "v2")], false)
        .unwrap();
    ce.dict_delete(ge.object_id, &["b"], false).unwrap();

    // stale_ok = false on eu-west forwards to us-east and observes authoritative state (a=v2, c=v2).
    let linear = cw
        .dict_scan(gw.object_id, b"", None, 10, 64, false)
        .unwrap();
    assert!(linear.done);
    assert_eq!(linear.live_len, 2);
    let pairs: Vec<(&[u8], &[u8])> = linear
        .entries
        .iter()
        .map(|e| (e.key.as_slice(), e.preview.as_slice()))
        .collect();
    assert_eq!(
        pairs,
        vec![(&b"a"[..], &b"v2"[..]), (&b"c"[..], &b"v2"[..])]
    );

    // stale_ok = true on eu-west serves from local cache (still has a=v1, b=v1).
    let stale = cw.dict_scan(gw.object_id, b"", None, 10, 64, true).unwrap();
    assert!(stale.done);
    let stale_pairs: Vec<(&[u8], &[u8])> = stale
        .entries
        .iter()
        .map(|e| (e.key.as_slice(), e.preview.as_slice()))
        .collect();
    assert_eq!(
        stale_pairs,
        vec![(&b"a"[..], &b"v1"[..]), (&b"b"[..], &b"v1"[..])]
    );
}

struct CountingBlobStore {
    inner: MemoryStore,
    get_calls: AtomicU64,
    get_range_calls: AtomicU64,
    get_range_bytes: AtomicU64,
    fail_get: std::sync::atomic::AtomicBool,
    fail_get_range: std::sync::atomic::AtomicBool,
}

impl CountingBlobStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            get_calls: AtomicU64::new(0),
            get_range_calls: AtomicU64::new(0),
            get_range_bytes: AtomicU64::new(0),
            fail_get: std::sync::atomic::AtomicBool::new(false),
            fail_get_range: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl BlobStore for CountingBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_get.load(Ordering::Relaxed) {
            return Err(BlobError::NotFound(*id));
        }
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.get_range_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_get_range.load(Ordering::Relaxed) {
            return Err(BlobError::NotFound(*id));
        }
        let bytes = self.inner.get_range(id, offset, len)?;
        self.get_range_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn dict_scan_spilled_values_use_range_reads_and_propagate_errors() {
    let store = Arc::new(CountingBlobStore::new());
    let cfg = DataServiceConfig {
        blob_spill_threshold: 1024,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            store.clone(),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let (_srv, mut client) = serve_and_connect(svc);
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "spill", "d"))
        .unwrap();

    // 5 spilled values (16 KiB each) + 5 inline values (32 bytes each).
    let mut expected_spilled: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for i in 0..5u8 {
        let k = format!("spilled/{i}").into_bytes();
        let mut v = vec![i.wrapping_add(0x40); 16 * 1024];
        v[0] = b'S';
        v[1] = i;
        client
            .dict_put(dict.object_id, &[(k.as_slice(), v.as_slice())], false)
            .unwrap();
        expected_spilled.push((k, v));
    }
    for i in 0..5u8 {
        let k = format!("inline/{i}").into_bytes();
        let v = vec![i.wrapping_add(0x10); 32];
        client
            .dict_put(dict.object_id, &[(k.as_slice(), v.as_slice())], false)
            .unwrap();
    }
    assert_eq!(store.list(None).unwrap().len(), 5);
    assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);

    // Scan with preview_bytes = 64: only 64 bytes per spilled value read via get_range, never get().
    let page = client
        .dict_scan(dict.object_id, b"", None, 20, 64, false)
        .unwrap();
    assert!(page.done);
    assert_eq!(page.live_len, 10);
    assert_eq!(page.entries.len(), 10);
    assert_eq!(
        store.get_calls.load(Ordering::Relaxed),
        0,
        "DictScan must never call BlobStore::get on spilled values"
    );
    assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 5);
    assert_eq!(store.get_range_bytes.load(Ordering::Relaxed), 5 * 64);

    for (k, full_val) in &expected_spilled {
        let e = page.entries.iter().find(|e| &e.key == k).unwrap();
        assert_eq!(e.value_len, full_val.len() as u64);
        assert_eq!(e.preview.as_slice(), &full_val[..64]);
    }

    // Scan with preview_bytes = 0: zero blob reads.
    let zero_page = client
        .dict_scan(dict.object_id, b"spilled/", None, 20, 0, false)
        .unwrap();
    assert!(zero_page.done);
    assert_eq!(zero_page.entries.len(), 5);
    assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);
    assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 5);
    for e in &zero_page.entries {
        assert_eq!(e.value_len, 16 * 1024);
        assert!(e.preview.is_empty());
    }

    // Range-read failure returns InternalError, matching DictGet on get() failure.
    store.fail_get_range.store(true, Ordering::Relaxed);
    let scan_err = client
        .dict_scan(dict.object_id, b"spilled/", None, 20, 64, false)
        .unwrap_err();
    assert_eq!(scan_err.status_code(), StatusCode::InternalError);

    store.fail_get.store(true, Ordering::Relaxed);
    let get_err = client
        .dict_get(dict.object_id, &[b"spilled/0".as_slice()], false)
        .unwrap_err();
    assert_eq!(get_err.status_code(), StatusCode::InternalError);
    assert_eq!(scan_err.status_code(), get_err.status_code());
}

#[test]
fn dict_scan_concurrent_writers_walk_guarantee() {
    use std::collections::HashSet;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;

    let svc = Arc::new(DataService::in_memory());
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let addr = srv.bound_addr().to_string();

    let mut setup = DataClient::connect_str(&addr).unwrap();
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "conc", "scan"))
        .unwrap();
    let oid = dict.object_id;

    let stable_count = 150usize;
    let mut stable_keys: HashSet<Vec<u8>> = HashSet::with_capacity(stable_count);
    for i in 0..stable_count {
        let k = format!("s/{i:04}").into_bytes();
        let v = format!("init-{i:04}-payload-0123456789abcdef").into_bytes();
        setup
            .dict_put(oid, &[(k.as_slice(), v.as_slice())], false)
            .unwrap();
        stable_keys.insert(k);
    }

    // Warm the ordered index before the concurrent walk loop so every measured walk runs on the
    // warm indexed path (the cold build-vs-writers race has its own dedicated test).
    let warmup = setup.dict_scan(oid, b"", None, 10, 16, false).unwrap();
    assert_eq!(warmup.entries.len(), 10);
    let warm_stats = svc.dict_scan_index_stats(oid).unwrap();
    assert!(warm_stats.has_index);
    assert_eq!(warm_stats.builds, 1);

    let num_writers = 3usize;
    let barrier = Arc::new(Barrier::new(num_writers + 1));
    let reader_done = Arc::new(AtomicBool::new(false));
    let writer_iters = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::with_capacity(num_writers);
    for tid in 0..num_writers {
        let addr = addr.clone();
        let barrier = Arc::clone(&barrier);
        let reader_done = Arc::clone(&reader_done);
        let writer_iters = Arc::clone(&writer_iters);
        handles.push(thread::spawn(move || {
            let mut c = DataClient::connect_str(&addr).unwrap();
            barrier.wait();
            for iter in 0..1500usize {
                if iter >= 50 && reader_done.load(Ordering::Relaxed) {
                    break;
                }
                // Overwrite a stable key (must stay live throughout).
                let sk = format!("s/{:04}", (iter * 7 + tid) % stable_count).into_bytes();
                let sv = format!("w{tid}-i{iter:04}-overwritten-value-padding").into_bytes();
                c.dict_put(oid, &[(sk.as_slice(), sv.as_slice())], false)
                    .unwrap();

                // Churn keys: put and delete in a disjoint key space ("c/...").
                let ck_put = format!("c/{tid}/{:03}", iter % 80).into_bytes();
                let ck_del = format!("c/{tid}/{:03}", (iter + 40) % 80).into_bytes();
                c.dict_put(oid, &[(ck_put.as_slice(), b"churn-val".as_slice())], false)
                    .unwrap();
                c.dict_delete(oid, &[ck_del.as_slice()], false).unwrap();
                writer_iters.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    let mut reader = DataClient::connect_str(&addr).unwrap();
    barrier.wait();
    for walk_idx in 0..25usize {
        let (entries, _, _, _) = walk_dict_scan(&mut reader, oid, b"", 17, 32, false);
        let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(entries.len());
        for e in &entries {
            assert!(
                seen.insert(e.key.clone()),
                "walk {walk_idx} returned duplicate key {:?}",
                e.key
            );
            assert!(e.value_len > 0);
            assert_eq!(e.preview.len(), (e.value_len as usize).min(32));
        }
        for sk in &stable_keys {
            assert!(
                seen.contains(sk),
                "walk {walk_idx} missed stable key {:?}",
                String::from_utf8_lossy(sk)
            );
        }
    }
    reader_done.store(true, Ordering::Relaxed);

    for h in handles {
        h.join().unwrap();
    }
    assert!(writer_iters.load(Ordering::Relaxed) >= (num_writers * 50) as u64);

    // Confirm all walks ran on the indexed path and the index remained exact after writers stopped.
    let final_stats = svc.dict_scan_index_stats(oid).unwrap();
    assert!(final_stats.has_index);
    assert_eq!(final_stats.builds, 1);
    assert!(final_stats.indexed_scans >= 25);
    assert!(final_stats.index_mutations > 0);
    let final_live = setup.dict_len(oid, false).unwrap();
    assert_eq!(final_stats.index_len as u64, final_live);
    let (final_scan, _, scan_live, _) = walk_dict_scan(&mut reader, oid, b"", 50, 16, false);
    let final_keys = setup.dict_keys(oid, b"", 0, 10_000, false).unwrap();
    assert!(final_keys.done);
    assert_eq!(scan_live, final_live);
    let scan_keys: Vec<Vec<u8>> = final_scan.into_iter().map(|e| e.key).collect();
    assert_eq!(scan_keys, final_keys.keys);
}

#[test]
fn dict_scan_is_pure_read_no_version_or_dirty_change() {
    let cfg_b = DataServiceConfig {
        region_id: 2,
        region_name: "reg-b".into(),
        ..DataServiceConfig::default()
    };
    let svc_b = Arc::new(
        DataService::open(
            cfg_b,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv_b = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_b),
    )
    .unwrap()
    .spawn();

    let mut cfg_a = DataServiceConfig {
        region_id: 1,
        region_name: "reg-a".into(),
        ..DataServiceConfig::default()
    };
    cfg_a
        .remote_regions
        .insert("reg-b".into(), srv_b.bound_addr().to_string());
    let svc_a = Arc::new(
        DataService::open(
            cfg_a,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    // No reaper on A: this test's calls are the only sender of its deltas.
    let (_srv_a, mut ca) = serve_and_connect_no_reaper(Arc::clone(&svc_a));
    let mut cb = DataClient::connect(srv_b.bound_addr()).unwrap();
    let da = ca
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "pure", "d"))
        .unwrap();
    let db = cb
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "pure", "d"))
        .unwrap();

    let mut keys = Vec::new();
    for i in 0..40u32 {
        let k = format!("k/{i:02}").into_bytes();
        let v = format!("val-{i:02}").into_bytes();
        ca.dict_put(da.object_id, &[(k.as_slice(), v.as_slice())], false)
            .unwrap();
        keys.push(k);
    }

    // Drain initial dirty deltas to reg-b.
    assert_eq!(svc_a.sync_cross_region_once(), 1);
    assert_eq!(svc_a.sync_cross_region_once(), 0);

    let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let before_get = ca.dict_get(da.object_id, &key_refs, false).unwrap();

    // Full multi-page scan must not change version, DictGet results, or dirty state.
    let (entries, ver_before, live_before, pages) =
        walk_dict_scan(&mut ca, da.object_id, b"", 11, 32, false);
    assert!(pages >= 4);
    assert_eq!(entries.len(), 40);
    assert_eq!(live_before, 40);

    let after_get = ca.dict_get(da.object_id, &key_refs, false).unwrap();
    assert_eq!(before_get, after_get);
    let check_again = ca.dict_scan(da.object_id, b"", None, 1, 0, false).unwrap();
    assert_eq!(check_again.dict_version, ver_before);
    assert_eq!(
        svc_a.sync_cross_region_once(),
        0,
        "DictScan must not mark entries dirty for cross-region sync"
    );

    // Scanning when dirty deltas already exist must also leave them intact for sync.
    ca.dict_put(da.object_id, &[("dirty-k", "dirty-v")], false)
        .unwrap();
    let (entries2, _, live2, _) = walk_dict_scan(&mut ca, da.object_id, b"", 11, 32, false);
    assert_eq!(entries2.len(), 41);
    assert_eq!(live2, 41);
    assert_eq!(svc_a.sync_cross_region_once(), 1);
    let synced = cb.dict_get(db.object_id, &["dirty-k"], false).unwrap();
    assert_eq!(synced[0].as_ref().unwrap().value, b"dirty-v");
}

#[test]
fn dict_scan_index_matches_model_across_all_mutations_snapshot_and_wal() {
    use std::collections::BTreeMap;

    const SEED: u64 = 0xD1C7_5CA4_2026_1201;
    let mut rng = SEED;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let dir = TempDirGuard::new("dict-scan-model");
    let wal = Arc::new(LocalWalDataLog::open(dir.path(), DurabilityMode::WalBuffered).unwrap());
    let blob_store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let clock = Arc::new(ManualClock::new(1_000_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_id: 1,
                region_name: "reg-a".into(),
                ..DataServiceConfig::default()
            },
            Arc::clone(&wal) as Arc<dyn DataLog>,
            Arc::clone(&blob_store),
            Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut client = DataClient::connect(srv.bound_addr()).unwrap();

    let mut reg_req = CreateOrOpenReq::named(ObjectKind::Dict, "model", "regional");
    reg_req.consistency = Consistency::Regional;
    reg_req.durable_default = true;
    let reg_oid = client.create_or_open(&reg_req).unwrap().object_id;

    let mut glob_req = CreateOrOpenReq::named(ObjectKind::Dict, "model", "global");
    glob_req.consistency = Consistency::Global;
    glob_req.durable_default = true;
    let glob_oid = client.create_or_open(&glob_req).unwrap().object_id;

    // Key universe across 4 prefixes plus exact prefix key `b/`.
    let mut universe: Vec<Vec<u8>> = Vec::with_capacity(65);
    universe.push(b"b/".to_vec());
    for i in 0..64u32 {
        let pref = match i % 4 {
            0 => "a/",
            1 => "b/",
            2 => "c/",
            _ => "z/",
        };
        universe.push(format!("{pref}k{:02}", i / 4).into_bytes());
    }

    let mut reg_model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut glob_model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut deleted_history: Vec<Vec<u8>> = Vec::new();
    let mut merge_ts_ms = 2_000_000u64;

    let verify_against_model = |cli: &mut DataClient,
                                service: &DataService,
                                oid: u64,
                                model: &BTreeMap<Vec<u8>, Vec<u8>>,
                                tag: &str| {
        for &(prefix, page_size) in &[
            (b"".as_slice(), 7u32),
            (b"b/".as_slice(), 5u32),
            (b"z/".as_slice(), 3u32),
        ] {
            let (entries, _, live_len, _) = walk_dict_scan(cli, oid, prefix, page_size, 32, false);
            assert_eq!(live_len, model.len() as u64, "{tag}: live_len mismatch");
            let expected: Vec<(&Vec<u8>, &Vec<u8>)> = model
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .collect();
            assert_eq!(
                entries.len(),
                expected.len(),
                "{tag}: len mismatch for prefix {:?}",
                String::from_utf8_lossy(prefix)
            );
            for (got, (exp_k, exp_v)) in entries.iter().zip(&expected) {
                assert_eq!(&got.key, *exp_k, "{tag}: key mismatch");
                assert_eq!(
                    got.value_len,
                    exp_v.len() as u64,
                    "{tag}: value_len mismatch"
                );
                assert_eq!(
                    got.preview.as_slice(),
                    &exp_v[..exp_v.len().min(32)],
                    "{tag}: preview mismatch"
                );
            }
        }
        let stats = service.dict_scan_index_stats(oid).unwrap();
        assert!(stats.has_index, "{tag}: expected warm index");
        assert_eq!(stats.index_len, model.len(), "{tag}: index_len drifted");
    };

    // Initial scan builds the index on both dicts.
    verify_against_model(&mut client, &svc, reg_oid, &reg_model, "init-reg");
    verify_against_model(&mut client, &svc, glob_oid, &glob_model, "init-glob");

    for step in 0..240u32 {
        clock.advance_ms(1);
        let op = next_u64() % 10;
        let idx = (next_u64() as usize) % universe.len();
        let key = universe[idx].clone();
        let val = format!("step-{step:04}-v-{}", next_u64() % 10_000).into_bytes();

        match op {
            // Put new or overwrite existing key.
            0 | 1 => {
                let was_live = reg_model.contains_key(&key);
                let muts_before = svc.dict_scan_index_stats(reg_oid).unwrap().index_mutations;
                client
                    .dict_put(reg_oid, &[(key.as_slice(), val.as_slice())], true)
                    .unwrap();
                let muts_after = svc.dict_scan_index_stats(reg_oid).unwrap().index_mutations;
                if was_live {
                    assert_eq!(
                        muts_after, muts_before,
                        "overwriting an existing live key must not touch the scan index"
                    );
                } else {
                    assert_eq!(muts_after, muts_before + 1);
                }
                reg_model.insert(key.clone(), val.clone());

                client
                    .dict_put(glob_oid, &[(key.as_slice(), val.as_slice())], true)
                    .unwrap();
                glob_model.insert(key, val);
            }
            // Delete key (live or absent).
            2 | 3 => {
                client
                    .dict_delete(reg_oid, &[key.as_slice()], true)
                    .unwrap();
                if reg_model.remove(&key).is_some() {
                    deleted_history.push(key.clone());
                }
                client
                    .dict_delete(glob_oid, &[key.as_slice()], true)
                    .unwrap();
                glob_model.remove(&key);
            }
            // Explicitly re-put a previously deleted (tombstoned) key.
            4 => {
                let target = deleted_history.pop().unwrap_or(key);
                client
                    .dict_put(reg_oid, &[(target.as_slice(), val.as_slice())], true)
                    .unwrap();
                reg_model.insert(target.clone(), val.clone());

                client
                    .dict_put(glob_oid, &[(target.as_slice(), val.as_slice())], true)
                    .unwrap();
                glob_model.insert(target, val);
            }
            // DictCas: put-swap, delete-swap, and mismatch.
            5 => {
                let cur = reg_model.get(&key).cloned();
                let new_val = if next_u64().is_multiple_of(2) {
                    Some(val.clone())
                } else {
                    None
                };
                let resp = client
                    .dict_cas(reg_oid, &key, cur.as_deref(), new_val.as_deref(), true)
                    .unwrap();
                assert!(resp.swapped);
                match new_val {
                    Some(v) => {
                        reg_model.insert(key.clone(), v);
                    }
                    None => {
                        if reg_model.remove(&key).is_some() {
                            deleted_history.push(key.clone());
                        }
                    }
                }
                // Also exercise a CAS mismatch (must leave model & index unchanged).
                let mismatch = client
                    .dict_cas(
                        reg_oid,
                        &key,
                        Some(b"definitely-wrong-expected"),
                        Some(b"unused"),
                        true,
                    )
                    .unwrap();
                assert!(!mismatch.swapped);
            }
            // DictTx: multi-key put + delete with read-version check.
            6 | 7 => {
                let k2 = universe[(idx + 7) % universe.len()].clone();
                let cur_ver = client.dict_get(reg_oid, &[key.as_slice()], false).unwrap()[0]
                    .as_ref()
                    .map_or(0, |it| it.version);
                let writes = vec![
                    DictTxWrite::Put {
                        key: key.clone(),
                        value: val.clone(),
                    },
                    DictTxWrite::Delete { key: k2.clone() },
                ];
                let (committed, _) = client
                    .dict_tx(reg_oid, &[(key.as_slice(), cur_ver)], &writes, true)
                    .unwrap();
                assert!(committed);
                reg_model.insert(key.clone(), val.clone());
                if reg_model.remove(&k2).is_some() {
                    deleted_history.push(k2.clone());
                }

                // Conflicting tx must abort and leave index intact.
                let bad_ver = cur_ver.wrapping_add(999);
                let conflict = client.dict_tx(
                    reg_oid,
                    &[(key.as_slice(), bad_ver)],
                    &[DictTxWrite::Delete { key: key.clone() }],
                    true,
                );
                assert_eq!(conflict.unwrap_err().status_code(), StatusCode::TxConflict);
            }
            // Cross-region SyncDictDelta (merge_delta): winning put, winning tombstone, and stale loser.
            8 => {
                merge_ts_ms += 10;
                let deleted = next_u64().is_multiple_of(3);
                let delta = DictDeltaEntry {
                    key: key.clone(),
                    deleted,
                    hlc_ms: merge_ts_ms,
                    logical: 0,
                    region_id: 2,
                    value: if deleted { Vec::new() } else { val.clone() },
                };
                let merged = client
                    .sync_dict_delta("model", "regional", 2, &[delta])
                    .unwrap();
                assert_eq!(merged, 1);
                if deleted {
                    if reg_model.remove(&key).is_some() {
                        deleted_history.push(key.clone());
                    }
                } else {
                    reg_model.insert(key.clone(), val.clone());
                }
                // Stale delta (hlc_ms = 1) must lose and leave model & index unchanged.
                let stale = DictDeltaEntry {
                    key: key.clone(),
                    deleted: !deleted,
                    hlc_ms: 1,
                    logical: 0,
                    region_id: 2,
                    value: b"stale".to_vec(),
                };
                let stale_merged = client
                    .sync_dict_delta("model", "regional", 2, &[stale])
                    .unwrap();
                assert_eq!(stale_merged, 0);
            }
            // Periodic clear on both Regional and Global dicts.
            _ => {
                if step.is_multiple_of(30) {
                    client.dict_clear(reg_oid, true).unwrap();
                    reg_model.clear();
                    client.dict_clear(glob_oid, true).unwrap();
                    glob_model.clear();
                    verify_against_model(&mut client, &svc, reg_oid, &reg_model, "after-clear-reg");
                    verify_against_model(
                        &mut client,
                        &svc,
                        glob_oid,
                        &glob_model,
                        "after-clear-glob",
                    );
                } else {
                    client
                        .dict_put(reg_oid, &[(key.as_slice(), val.as_slice())], true)
                        .unwrap();
                    reg_model.insert(key.clone(), val.clone());
                    client
                        .dict_put(glob_oid, &[(key.as_slice(), val.as_slice())], true)
                        .unwrap();
                    glob_model.insert(key, val);
                }
            }
        }

        if step % 15 == 14 {
            verify_against_model(&mut client, &svc, reg_oid, &reg_model, "loop-reg");
            verify_against_model(&mut client, &svc, glob_oid, &glob_model, "loop-glob");
        }
    }

    verify_against_model(&mut client, &svc, reg_oid, &reg_model, "final-reg");
    verify_against_model(&mut client, &svc, glob_oid, &glob_model, "final-glob");

    // 2. Snapshot & restore: index is derived state (absent after restore), rebuilds cleanly,
    // and stays equal to the model under further mutations.
    let snap = svc
        .encode_snapshot(10, rvisor_protocol::LeaderTerm(1))
        .unwrap();
    let svc_restored = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_id: 1,
                region_name: "reg-a".into(),
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(2_000_000)),
        )
        .unwrap(),
    );
    svc_restored.restore_snapshot(&snap).unwrap();
    assert!(
        !svc_restored
            .dict_scan_index_stats(reg_oid)
            .unwrap()
            .has_index,
        "restored snapshot must not carry a scan index"
    );
    assert!(
        !svc_restored
            .dict_scan_index_stats(glob_oid)
            .unwrap()
            .has_index,
        "restored snapshot must not carry a scan index"
    );

    let srv_restored = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_restored),
    )
    .unwrap()
    .spawn();
    let mut cli_restored = DataClient::connect(srv_restored.bound_addr()).unwrap();
    let mut restored_reg_model = reg_model.clone();
    let mut restored_glob_model = glob_model.clone();
    verify_against_model(
        &mut cli_restored,
        &svc_restored,
        reg_oid,
        &restored_reg_model,
        "snapshot-reg",
    );
    verify_against_model(
        &mut cli_restored,
        &svc_restored,
        glob_oid,
        &restored_glob_model,
        "snapshot-glob",
    );
    // Post-restore mutations (put, delete, re-put, clear).
    cli_restored
        .dict_put(
            reg_oid,
            &[(b"b/snap-new".as_slice(), b"v1".as_slice())],
            false,
        )
        .unwrap();
    restored_reg_model.insert(b"b/snap-new".to_vec(), b"v1".to_vec());
    cli_restored
        .dict_delete(reg_oid, &[b"b/snap-new".as_slice()], false)
        .unwrap();
    restored_reg_model.remove(b"b/snap-new".as_slice());
    cli_restored
        .dict_put(
            reg_oid,
            &[(b"b/snap-new".as_slice(), b"v2".as_slice())],
            false,
        )
        .unwrap();
    restored_reg_model.insert(b"b/snap-new".to_vec(), b"v2".to_vec());
    verify_against_model(
        &mut cli_restored,
        &svc_restored,
        reg_oid,
        &restored_reg_model,
        "snapshot-reg-post-mut",
    );
    cli_restored.dict_clear(glob_oid, false).unwrap();
    restored_glob_model.clear();
    verify_against_model(
        &mut cli_restored,
        &svc_restored,
        glob_oid,
        &restored_glob_model,
        "snapshot-glob-post-clear",
    );
    drop(cli_restored);
    srv_restored.shutdown();

    // 3. WAL replay: reopen from the same WAL directory, verify index is absent initially,
    // rebuilds cleanly, and stays equal to the model under further mutations.
    drop(client);
    srv.shutdown();
    drop(svc);
    drop(wal);

    let wal_reopen =
        Arc::new(LocalWalDataLog::open(dir.path(), DurabilityMode::WalBuffered).unwrap());
    let svc_replayed = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_id: 1,
                region_name: "reg-a".into(),
                ..DataServiceConfig::default()
            },
            wal_reopen as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(3_000_000)),
        )
        .unwrap(),
    );
    assert!(
        !svc_replayed
            .dict_scan_index_stats(reg_oid)
            .unwrap()
            .has_index,
        "WAL replay must not pre-build a scan index"
    );
    let srv_replayed = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_replayed),
    )
    .unwrap()
    .spawn();
    let mut cli_replayed = DataClient::connect(srv_replayed.bound_addr()).unwrap();
    verify_against_model(
        &mut cli_replayed,
        &svc_replayed,
        reg_oid,
        &reg_model,
        "wal-reg",
    );
    verify_against_model(
        &mut cli_replayed,
        &svc_replayed,
        glob_oid,
        &glob_model,
        "wal-glob",
    );
    cli_replayed
        .dict_put(
            reg_oid,
            &[(b"z/wal-new".as_slice(), b"wal-val".as_slice())],
            true,
        )
        .unwrap();
    reg_model.insert(b"z/wal-new".to_vec(), b"wal-val".to_vec());
    verify_against_model(
        &mut cli_replayed,
        &svc_replayed,
        reg_oid,
        &reg_model,
        "wal-reg-post-mut",
    );
    drop(cli_replayed);
    srv_replayed.shutdown();

    // 4. Remote-homed Global dict local cache paths (`apply_cache_put` / `apply_cache_delete`).
    let svc_home = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_id: 1,
                region_name: "home".into(),
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(4_000_000)),
        )
        .unwrap(),
    );
    let srv_home = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_home),
    )
    .unwrap()
    .spawn();
    let mut cfg_edge = DataServiceConfig {
        region_id: 2,
        region_name: "edge".into(),
        ..DataServiceConfig::default()
    };
    cfg_edge
        .remote_regions
        .insert("home".into(), srv_home.bound_addr().to_string());
    let svc_edge = Arc::new(
        DataService::open(
            cfg_edge,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(4_000_000)),
        )
        .unwrap(),
    );
    let srv_edge = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_edge),
    )
    .unwrap()
    .spawn();

    let mut ch = DataClient::connect(srv_home.bound_addr()).unwrap();
    let mut ce = DataClient::connect(srv_edge.bound_addr()).unwrap();
    let mut g_home_req = CreateOrOpenReq::named(ObjectKind::Dict, "cache-scan", "g");
    g_home_req.consistency = Consistency::Global;
    g_home_req.home_region = "home".into();
    let home_oid = ch.create_or_open(&g_home_req).unwrap().object_id;
    let edge_oid = ce.create_or_open(&g_home_req).unwrap().object_id;

    // Warm local cache index on edge via stale_ok scan.
    let init_edge = ce.dict_scan(edge_oid, b"", None, 10, 16, true).unwrap();
    assert!(init_edge.entries.is_empty());
    assert!(svc_edge.dict_scan_index_stats(edge_oid).unwrap().has_index);

    // Forwarded put caches locally via `apply_cache_put`.
    ce.dict_put(edge_oid, &[("k1", "v1"), ("k2", "v2")], false)
        .unwrap();
    let cached1 = ce.dict_scan(edge_oid, b"", None, 10, 16, true).unwrap();
    let keys1: Vec<Vec<u8>> = cached1.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys1, vec![b"k1".to_vec(), b"k2".to_vec()]);

    // Delete on home, then forwarded DictGet on edge observes absence -> `apply_cache_delete`.
    ch.dict_delete(home_oid, &["k1"], false).unwrap();
    let got = ce.dict_get(edge_oid, &["k1"], false).unwrap();
    assert!(got[0].is_none());
    let cached2 = ce.dict_scan(edge_oid, b"", None, 10, 16, true).unwrap();
    let keys2: Vec<Vec<u8>> = cached2.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys2, vec![b"k2".to_vec()]);
    assert_eq!(
        svc_edge.dict_scan_index_stats(edge_oid).unwrap().index_len,
        1
    );
}

#[test]
fn dict_scan_index_build_races_concurrent_writers() {
    use std::collections::HashSet;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;

    let svc = Arc::new(DataService::in_memory());
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let addr = srv.bound_addr().to_string();

    let mut setup = DataClient::connect_str(&addr).unwrap();
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "race-build", "d"))
        .unwrap();
    let oid = dict.object_id;

    // Seed 40,000 keys so the out-of-lock sort + BTreeSet construction takes several milliseconds
    // and genuinely overlaps with the 4 concurrent writer threads.
    let stable_count = 500usize;
    let mut stable_keys: HashSet<Vec<u8>> = HashSet::with_capacity(stable_count);
    let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(1000);
    for i in 0..stable_count {
        let k = format!("stable/{i:04}").into_bytes();
        stable_keys.insert(k.clone());
        batch.push((k, b"stable-init-val".to_vec()));
    }
    for i in 0..5_000usize {
        batch.push((format!("churn/{i:05}").into_bytes(), b"churn-init".to_vec()));
        if batch.len() == 1000 {
            setup.dict_put(oid, &batch, false).unwrap();
            batch.clear();
        }
    }
    for i in 0..34_500usize {
        batch.push((format!("fill/{i:05}").into_bytes(), b"fill-val".to_vec()));
        if batch.len() == 1000 {
            setup.dict_put(oid, &batch, false).unwrap();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        setup.dict_put(oid, &batch, false).unwrap();
    }

    assert!(!svc.dict_scan_index_stats(oid).unwrap().has_index);

    let num_writers = 4usize;
    let barrier = Arc::new(Barrier::new(num_writers + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let writer_ops = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::with_capacity(num_writers);
    for tid in 0..num_writers {
        let addr = addr.clone();
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        let writer_ops = Arc::clone(&writer_ops);
        handles.push(thread::spawn(move || {
            let mut c = DataClient::connect_str(&addr).unwrap();
            barrier.wait();
            let mut i = 0usize;
            while !stop.load(Ordering::Relaxed) || i < 40 {
                // Insert a brand-new key, delete a churn key, overwrite a stable key.
                let nk = format!("race_new/{tid}/{i:06}").into_bytes();
                let dk = format!("churn/{:05}", (tid * 1000 + i) % 5_000).into_bytes();
                let sk = format!("stable/{:04}", (tid * 97 + i) % stable_count).into_bytes();
                c.dict_put(
                    oid,
                    &[
                        (nk.as_slice(), b"new-race-val".as_slice()),
                        (sk.as_slice(), b"stable-updated".as_slice()),
                    ],
                    false,
                )
                .unwrap();
                c.dict_delete(oid, &[dk.as_slice()], false).unwrap();
                writer_ops.fetch_add(1, Ordering::Relaxed);
                i += 1;
                if i >= 2000 {
                    break;
                }
            }
        }));
    }

    let mut reader = DataClient::connect_str(&addr).unwrap();
    barrier.wait();
    // Wait until writers are actively mutating the dict before triggering the cold index build.
    while writer_ops.load(Ordering::Relaxed) < 20 {
        thread::yield_now();
    }

    // First walk triggers the cold build racing active writers; follow with two more walks.
    for walk_idx in 0..3usize {
        let (entries, _, _, _) = walk_dict_scan(&mut reader, oid, b"stable/", 37, 16, false);
        let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(entries.len());
        for e in &entries {
            assert!(
                seen.insert(e.key.clone()),
                "race walk {walk_idx} duplicated key {:?}",
                e.key
            );
        }
        for sk in &stable_keys {
            assert!(
                seen.contains(sk),
                "race walk {walk_idx} missed stable key {:?}",
                String::from_utf8_lossy(sk)
            );
        }
    }

    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }

    // After writers quiesce, every key in the dict (including every key written during the build)
    // must match a full `DictKeys` sort exactly.
    let stats = svc.dict_scan_index_stats(oid).unwrap();
    assert!(stats.has_index);
    assert!(stats.builds >= 1);
    let final_live = setup.dict_len(oid, false).unwrap();
    assert_eq!(stats.index_len as u64, final_live);

    let (scan_entries, _, scan_live, _) = walk_dict_scan(&mut reader, oid, b"", 200, 0, false);
    assert_eq!(scan_live, final_live);
    let mut expected_keys = Vec::with_capacity(final_live as usize);
    let mut cursor = 0u64;
    loop {
        let resp = setup.dict_keys(oid, b"", cursor, 5000, false).unwrap();
        expected_keys.extend(resp.keys);
        if resp.done {
            break;
        }
        cursor = resp.next_cursor;
    }
    let got_keys: Vec<Vec<u8>> = scan_entries.into_iter().map(|e| e.key).collect();
    assert_eq!(got_keys.len(), expected_keys.len());
    assert_eq!(got_keys, expected_keys);
}

#[test]
fn dict_scan_index_idle_drop_no_write_cost_and_rebuild() {
    let clock = Arc::new(ManualClock::new(10_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut client = DataClient::connect(srv.bound_addr()).unwrap();

    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "idle", "d"))
        .unwrap();
    let oid = dict.object_id;

    // Writes before any scan never build or touch an index.
    for i in 0..100u32 {
        let k = format!("k/{i:03}");
        client
            .dict_put(oid, &[(k.as_bytes(), b"v".as_slice())], false)
            .unwrap();
    }
    let s0 = svc.dict_scan_index_stats(oid).unwrap();
    assert!(!s0.has_index);
    assert_eq!(s0.index_len, 0);
    assert_eq!(s0.builds, 0);
    assert_eq!(s0.drops, 0);
    assert_eq!(s0.index_mutations, 0);

    // First scan at t = 10_000 builds the index.
    let p1 = client.dict_scan(oid, b"", None, 10, 8, false).unwrap();
    assert_eq!(p1.entries.len(), 10);
    let s1 = svc.dict_scan_index_stats(oid).unwrap();
    assert!(s1.has_index);
    assert_eq!(s1.index_len, 100);
    assert_eq!(s1.builds, 1);
    assert_eq!(s1.drops, 0);

    // New key increments index_mutations; overwrite does not.
    client
        .dict_put(oid, &[(b"k/100".as_slice(), b"new".as_slice())], false)
        .unwrap();
    assert_eq!(svc.dict_scan_index_stats(oid).unwrap().index_mutations, 1);
    client
        .dict_put(
            oid,
            &[(b"k/100".as_slice(), b"overwritten".as_slice())],
            false,
        )
        .unwrap();
    assert_eq!(svc.dict_scan_index_stats(oid).unwrap().index_mutations, 1);

    // 1 ms before the 60 s idle deadline: index is still kept.
    clock.advance_ms(DEFAULT_DICT_SCAN_INDEX_IDLE_MS - 1);
    svc.tick_reaper();
    let s2 = svc.dict_scan_index_stats(oid).unwrap();
    assert!(s2.has_index);
    assert_eq!(s2.drops, 0);

    // Another scan refreshes the idle timer.
    let _ = client.dict_scan(oid, b"", None, 5, 8, false).unwrap();
    clock.advance_ms(DEFAULT_DICT_SCAN_INDEX_IDLE_MS - 1);
    svc.tick_reaper();
    assert!(svc.dict_scan_index_stats(oid).unwrap().has_index);

    // Advancing 1 more ms reaches 60,000 ms idle -> tick_reaper drops the index.
    clock.advance_ms(1);
    svc.tick_reaper();
    let s_dropped = svc.dict_scan_index_stats(oid).unwrap();
    assert!(
        !s_dropped.has_index,
        "index must be dropped after idle period"
    );
    assert_eq!(
        s_dropped.index_len, 0,
        "dropped dict must hold no index entries"
    );
    assert_eq!(s_dropped.drops, 1);
    let muts_at_drop = s_dropped.index_mutations;

    // Writes after the drop pay zero index updates.
    client
        .dict_put(
            oid,
            &[(b"k/101".as_slice(), b"after-drop".as_slice())],
            false,
        )
        .unwrap();
    client
        .dict_delete(oid, &[b"k/000".as_slice()], false)
        .unwrap();
    let s_post_write = svc.dict_scan_index_stats(oid).unwrap();
    assert!(!s_post_write.has_index);
    assert_eq!(
        s_post_write.index_mutations, muts_at_drop,
        "writes after idle drop must pay no index updates"
    );

    // A later scan rebuilds the index and reflects all mutations made while dropped.
    clock.advance_ms(1_000);
    let (entries, _, live_len, _) = walk_dict_scan(&mut client, oid, b"", 50, 16, false);
    assert_eq!(live_len, 101);
    assert_eq!(entries.len(), 101);
    assert!(!entries.iter().any(|e| e.key == b"k/000"));
    assert!(
        entries
            .iter()
            .any(|e| e.key == b"k/101" && e.preview == b"after-drop")
    );

    let s_rebuilt = svc.dict_scan_index_stats(oid).unwrap();
    assert!(s_rebuilt.has_index);
    assert_eq!(s_rebuilt.builds, 2);
    assert_eq!(s_rebuilt.index_len, 101);
}

#[test]
fn dict_scan_long_tombstone_run_and_prefix_range_start() {
    let svc = Arc::new(DataService::in_memory());
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut client = DataClient::connect(srv.bound_addr()).unwrap();

    // Regional dict keeps tombstones in `entries` on delete.
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "tomb", "d");
    req.consistency = Consistency::Regional;
    let oid = client.create_or_open(&req).unwrap().object_id;

    // 10,000 keys before our target prefix (`aaa/...`), 10,000 keys under `tomb/` that will be
    // deleted into tombstones, exact prefix key `tomb/`, 10 live keys `tomb/z00..z09`, and 10
    // keys `zzz/00..09`.
    let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(1000);
    for i in 0..10_000u32 {
        batch.push((format!("aaa/{i:05}").into_bytes(), b"a".to_vec()));
        if batch.len() == 1000 {
            client.dict_put(oid, &batch, false).unwrap();
            batch.clear();
        }
    }
    let mut tomb_keys: Vec<Vec<u8>> = Vec::with_capacity(10_000);
    for i in 0..10_000u32 {
        let k = format!("tomb/{i:05}").into_bytes();
        tomb_keys.push(k.clone());
        batch.push((k, b"t".to_vec()));
        if batch.len() == 1000 {
            client.dict_put(oid, &batch, false).unwrap();
            batch.clear();
        }
    }
    batch.push((b"tomb/".to_vec(), b"exact".to_vec()));
    for i in 0..10u32 {
        batch.push((format!("tomb/z{i:02}").into_bytes(), b"live".to_vec()));
        batch.push((format!("zzz/{i:02}").into_bytes(), b"z".to_vec()));
    }
    client.dict_put(oid, &batch, false).unwrap();

    // Warm the index first so deletes also exercise live index removal of 10,000 keys.
    let _ = client.dict_scan(oid, b"zzz/", None, 5, 8, false).unwrap();
    for chunk in tomb_keys.chunks(1000) {
        client.dict_delete(oid, chunk, false).unwrap();
    }

    // Scanning `tomb/` must skip all 10,000 `aaa/` keys and all 10,000 `tomb/` tombstones.
    let page = client
        .dict_scan(oid, b"tomb/", None, 20, 16, false)
        .unwrap();
    assert!(page.done);
    let mut expected = vec![b"tomb/".to_vec()];
    for i in 0..10u32 {
        expected.push(format!("tomb/z{i:02}").into_bytes());
    }
    let got: Vec<Vec<u8>> = page.entries.iter().map(|e| e.key.clone()).collect();
    assert_eq!(got, expected);

    let stats = svc.dict_scan_index_stats(oid).unwrap();
    assert_eq!(stats.index_len, 10_000 + 11 + 10);
    assert!(
        stats.last_keys_examined <= 11,
        "expected <= 11 examined keys with live-only index, got {}",
        stats.last_keys_examined
    );

    // `after_key < prefix` must start at `Included(prefix)` and include exact key `tomb/`.
    let page_before = client
        .dict_scan(oid, b"tomb/", Some(b"aaa/5000"), 20, 16, false)
        .unwrap();
    assert!(page_before.done);
    let got_before: Vec<Vec<u8>> = page_before.entries.iter().map(|e| e.key.clone()).collect();
    assert_eq!(got_before, expected);
    assert!(svc.dict_scan_index_stats(oid).unwrap().last_keys_examined <= 11);

    // `after_key == prefix` must exclude `tomb/` and start at `tomb/z00`.
    let page_eq = client
        .dict_scan(oid, b"tomb/", Some(b"tomb/"), 20, 16, false)
        .unwrap();
    assert!(page_eq.done);
    let got_eq: Vec<Vec<u8>> = page_eq.entries.iter().map(|e| e.key.clone()).collect();
    assert_eq!(got_eq, &expected[1..]);

    // Prefix near the end (`zzz/`) must start directly at `zzz/` without scanning `aaa/`.
    let page_zzz = client.dict_scan(oid, b"zzz/", None, 20, 16, false).unwrap();
    assert!(page_zzz.done);
    assert_eq!(page_zzz.entries.len(), 10);
    assert!(svc.dict_scan_index_stats(oid).unwrap().last_keys_examined <= 10);

    // Delete remaining live `tomb/` keys -> 10,011 tombstones, 0 live keys under `tomb/`.
    client.dict_delete(oid, &expected, false).unwrap();
    let page_empty = client
        .dict_scan(oid, b"tomb/", None, 20, 16, false)
        .unwrap();
    assert!(page_empty.done);
    assert!(page_empty.entries.is_empty());
    assert_eq!(
        svc.dict_scan_index_stats(oid).unwrap().last_keys_examined,
        0
    );
}

fn walk_object_scan(
    client: &mut DataClient,
    namespace: &str,
    kind_filter: Option<ObjectKind>,
    name_prefix: &str,
    limit: u32,
) -> (Vec<ObjectScanEntry>, usize, usize) {
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0usize;
    let mut empty_non_done_pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 20_000, "ObjectScan walk did not terminate");
        let page = client
            .object_scan(namespace, kind_filter, name_prefix, after.as_deref(), limit)
            .expect("object_scan");
        let eff_limit = if limit == 0 {
            MAX_OBJECT_SCAN_LIMIT as usize
        } else {
            (limit as usize).min(MAX_OBJECT_SCAN_LIMIT as usize)
        };
        assert!(
            page.entries.len() <= eff_limit,
            "page length {} exceeded limit {eff_limit}",
            page.entries.len()
        );
        if let Some(ref prev) = after
            && !page.done
        {
            assert!(
                page.cursor.as_str() > prev.as_str(),
                "cursor did not advance: prev={prev:?}, next={:?}",
                page.cursor
            );
        }
        if !page.done && page.entries.is_empty() {
            empty_non_done_pages += 1;
        }
        for e in &page.entries {
            assert!(
                e.name.starts_with(name_prefix),
                "entry {:?} does not match prefix {name_prefix:?}",
                e.name
            );
            if let Some(k) = kind_filter {
                assert_eq!(e.kind, k, "entry {:?} kind mismatch", e.name);
            }
            if let Some(ref prev) = after {
                assert!(
                    e.name.as_str() > prev.as_str(),
                    "entry {:?} not > cursor {prev:?}",
                    e.name
                );
            }
        }
        for w in page.entries.windows(2) {
            assert!(
                w[0].name < w[1].name,
                "entries out of order: {:?} vs {:?}",
                w[0].name,
                w[1].name
            );
        }
        all.extend(page.entries);
        if page.done {
            break;
        }
        assert!(!page.cursor.is_empty(), "non-done page must return cursor");
        after = Some(page.cursor);
    }
    (all, pages, empty_non_done_pages)
}

#[test]
fn open_object_resolves_all_kinds_and_never_creates() {
    let (srv, mut client) = spawn_in_memory_server();
    let all_kinds = [
        ObjectKind::Ring,
        ObjectKind::Queue,
        ObjectKind::Dict,
        ObjectKind::Counter,
        ObjectKind::Lock,
        ObjectKind::RLock,
        ObjectKind::RWLock,
        ObjectKind::Future,
    ];

    let mut created_resps = Vec::new();
    for (i, &kind) in all_kinds.iter().enumerate() {
        let name = format!("obj-{i}-{kind:?}");
        let resp = client
            .create_or_open(&CreateOrOpenReq::named(kind, "ns-main", &name))
            .expect("create_or_open");
        assert!(resp.created);
        created_resps.push((name, resp));
    }

    // Open each existing object with kind = None (0), right kind, and wrong kind.
    for (name, expected) in &created_resps {
        let any = client
            .open_object("ns-main", name, None)
            .expect("open_object any kind");
        assert!(!any.created);
        assert_eq!(any.object_id, expected.object_id);
        assert_eq!(any.kind, expected.kind);
        assert_eq!(any.consistency, expected.consistency);
        assert_eq!(any.read_token, expected.read_token);
        assert_eq!(any.write_token, expected.write_token);

        let exact = client
            .open_object("ns-main", name, Some(expected.kind))
            .expect("open_object exact kind");
        assert_eq!(exact, any);

        let wrong_kind = if expected.kind == ObjectKind::Dict {
            ObjectKind::Queue
        } else {
            ObjectKind::Dict
        };
        let err = client
            .open_object("ns-main", name, Some(wrong_kind))
            .expect_err("wrong kind must fail");
        assert_eq!(err.status_code(), StatusCode::KindMismatch);
    }

    // Missing name, empty name, and name only present in another namespace.
    let before_list = client.list_objects("", None).expect("list_objects");
    let before_count = before_list.len();
    let max_id_before = before_list.iter().map(|o| o.object_id).max().unwrap();

    let err = client
        .open_object("ns-main", "does-not-exist", None)
        .expect_err("missing name");
    assert_eq!(err.status_code(), StatusCode::NotFound);

    let err = client
        .open_object("ns-main", "does-not-exist", Some(ObjectKind::Dict))
        .expect_err("missing name with kind");
    assert_eq!(err.status_code(), StatusCode::NotFound);

    let err = client
        .open_object("ns-main", "", None)
        .expect_err("empty name");
    assert_eq!(err.status_code(), StatusCode::InvalidArgument);

    let err = client
        .open_object("ns-other", &created_resps[0].0, None)
        .expect_err("name in other namespace only");
    assert_eq!(err.status_code(), StatusCode::NotFound);

    // Invalid kind discriminant returns InvalidArgument.
    let mut raw_w = BinWriter::with_capacity(32);
    raw_w.write_str("ns-main");
    raw_w.write_str(&created_resps[0].0);
    raw_w.write_u8(99);
    client
        .send_pipelined(Opcode::OpenObject, 0, raw_w.as_slice())
        .unwrap();
    client.flush().unwrap();
    let err = client.recv_raw().unwrap_err();
    assert_eq!(err.status_code(), StatusCode::InvalidArgument);

    // None of the OpenObject calls created anything or bumped next_object_id.
    let after_list = client.list_objects("", None).expect("list_objects");
    assert_eq!(after_list.len(), before_count);
    let next_obj = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "ns-main",
            "after-opens",
        ))
        .expect("create next");
    assert_eq!(
        next_obj.object_id,
        max_id_before + 1,
        "OpenObject must not advance next_object_id"
    );

    // After DeleteObject, OpenObject returns NotFound and ObjectScan does not see a phantom
    // trailing entry in `by_name`.
    let target_name = &created_resps[2].0;
    let target_id = created_resps[2].1.object_id;
    assert!(client.delete_object(target_id).expect("delete_object"));
    let err = client
        .open_object("ns-main", target_name, None)
        .expect_err("deleted object must return NotFound");
    assert_eq!(err.status_code(), StatusCode::NotFound);

    client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns-del",
            "a-keep",
        ))
        .expect("create a-keep");
    let z_del = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns-del", "z-del"))
        .expect("create z-del");
    assert!(client.delete_object(z_del.object_id).expect("delete z-del"));
    let page = client
        .object_scan("ns-del", None, "", None, 1)
        .expect("scan ns-del");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].name, "a-keep");
    assert!(
        page.done,
        "deleted trailing object must be removed from by_name so done=true"
    );

    srv.shutdown();
}

#[test]
fn open_object_does_not_forward_unopened_remote_global() {
    // Two regions configured as peers: a Global object created only in region B has never been
    // opened in region A, so region A's OpenObject must answer NotFound without forwarding.
    let dir_b = TempDirGuard::new("open-global-b");
    let log_b = Arc::new(
        LocalWalDataLog::open(dir_b.path(), DurabilityMode::WalBuffered).expect("open wal b"),
    );
    let svc_b = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_id: 2,
                region_name: "eu-west".into(),
                ..DataServiceConfig::default()
            },
            log_b,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open svc b"),
    );
    let (srv_b, mut cli_b) = serve_and_connect(svc_b);

    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "global-ns", "remote-only");
    req.consistency = Consistency::Global;
    req.home_region = "eu-west".into();
    let created_b = cli_b.create_or_open(&req).expect("create in B");
    assert!(created_b.created);

    let dir_a = TempDirGuard::new("open-global-a");
    let log_a = Arc::new(
        LocalWalDataLog::open(dir_a.path(), DurabilityMode::WalBuffered).expect("open wal a"),
    );
    let mut remotes = HashMap::new();
    remotes.insert("eu-west".into(), srv_b.bound_addr().to_string());
    let svc_a = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_id: 1,
                region_name: "us-west".into(),
                remote_regions: remotes,
                ..DataServiceConfig::default()
            },
            log_a,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open svc a"),
    );
    let (srv_a, mut cli_a) = serve_and_connect(svc_a);

    let err = cli_a
        .open_object("global-ns", "remote-only", None)
        .expect_err("unopened remote Global object must return NotFound locally");
    assert_eq!(err.status_code(), StatusCode::NotFound);

    // Once opened via CreateOrOpenObject in region A, OpenObject resolves it locally.
    let opened_a = cli_a.create_or_open(&req).expect("open global in A");
    let resolved_a = cli_a
        .open_object("global-ns", "remote-only", Some(ObjectKind::Dict))
        .expect("open_object after local open");
    assert!(!resolved_a.created);
    assert_eq!(resolved_a.object_id, opened_a.object_id);
    assert_eq!(resolved_a.consistency, Consistency::Global);

    srv_a.shutdown();
    srv_b.shutdown();
}

#[test]
fn object_scan_paging_prefixes_kind_filter_and_bounds() {
    let svc = Arc::new(DataService::in_memory());
    let mut expected_main: Vec<(String, ObjectKind)> = Vec::new();

    // Seed 4,600 named objects in "ns-b":
    // - 20 objects at start prefix "aa/" (Dict)
    // - 4,500 objects at middle prefix "mid/" where the first 4,300 are Counters and the last
    //   200 are Dicts/Queues/Rings (exceeding MAX_OBJECT_SCAN_EXAMINED = 4096 rejected in a row!)
    // - 50 objects at end prefix "zz/" (mixed kinds)
    // - 30 objects starting with the maximum UTF-8 scalar U+10FFFF
    for i in 0..20usize {
        let name = format!("aa/{i:04}");
        svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "ns-b", &name))
            .unwrap();
        expected_main.push((name, ObjectKind::Dict));
    }
    for i in 0..4_500usize {
        let name = format!("mid/{i:05}");
        let kind = if i < 4_300 {
            ObjectKind::Counter
        } else if i < 4_400 {
            ObjectKind::Dict
        } else if i < 4_450 {
            ObjectKind::Queue
        } else {
            ObjectKind::Ring
        };
        let mut req = CreateOrOpenReq::named(kind, "ns-b", &name);
        if kind == ObjectKind::Ring {
            req.capacity = 4;
        }
        svc.create_or_open_internal(req).unwrap();
        expected_main.push((name, kind));
    }
    for i in 0..50usize {
        let name = format!("zz/{i:04}");
        let kind = match i % 3 {
            0 => ObjectKind::Dict,
            1 => ObjectKind::Lock,
            _ => ObjectKind::Future,
        };
        svc.create_or_open_internal(CreateOrOpenReq::named(kind, "ns-b", &name))
            .unwrap();
        expected_main.push((name, kind));
    }
    let max_utf8_prefix = "\u{10FFFF}\u{10FFFF}";
    for i in 0..30usize {
        let name = format!("{max_utf8_prefix}-{i:03}");
        svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "ns-b", &name))
            .unwrap();
        expected_main.push((name, ObjectKind::Dict));
    }
    expected_main.sort_by(|a, b| a.0.cmp(&b.0));

    // Add ephemeral objects in "ns-b" (standalone and session-owned): must NOT appear in scan.
    let (srv, mut client) = serve_and_connect(Arc::clone(&svc));
    let (sid, _) = client.open_session(60_000, "scan-sess").unwrap();
    client
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "ns-b", 0))
        .unwrap();
    client
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Queue, "ns-b", sid))
        .unwrap();

    // Add objects with identical names in lexicographically adjacent namespaces "ns-a" and "ns-c".
    for other_ns in ["ns-a", "ns-c"] {
        for name in ["aa/0000", "mid/00000", "zz/0000", "zzz-only-in-other"] {
            client
                .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, other_ns, name))
                .unwrap();
        }
    }

    // Empty namespace and invalid kind_filter rejected with InvalidArgument.
    assert_eq!(
        client
            .object_scan("", None, "", None, 10)
            .unwrap_err()
            .status_code(),
        StatusCode::InvalidArgument
    );
    let mut bad_kind = BinWriter::with_capacity(32);
    bad_kind.write_str("ns-b");
    bad_kind.write_u8(99);
    bad_kind.write_str("");
    bad_kind.write_opt_str(None);
    bad_kind.write_u32(10);
    client
        .send_pipelined(Opcode::ObjectScan, 0, bad_kind.as_slice())
        .unwrap();
    client.flush().unwrap();
    assert_eq!(
        client.recv_raw().unwrap_err().status_code(),
        StatusCode::InvalidArgument
    );

    // Invalid UTF-8 (all 0xff bytes) in name_prefix is rejected at framing with InvalidFrame.
    let mut bad_utf8 = BinWriter::with_capacity(32);
    bad_utf8.write_str("ns-b");
    bad_utf8.write_u8(0);
    bad_utf8.write_bytes(&[0xff, 0xff, 0xff]);
    bad_utf8.write_opt_str(None);
    bad_utf8.write_u32(10);
    client
        .send_pipelined(Opcode::ObjectScan, 0, bad_utf8.as_slice())
        .unwrap();
    client.flush().unwrap();
    assert_eq!(
        client.recv_raw().unwrap_err().status_code(),
        StatusCode::InvalidFrame
    );

    // Nonexistent namespace returns done = true, empty entries, empty cursor.
    let missing = client
        .object_scan("ns-missing", None, "", None, 10)
        .unwrap();
    assert!(missing.done);
    assert!(missing.entries.is_empty());
    assert!(missing.cursor.is_empty());

    // Full walks across several page sizes: 0 (server max 200), 200, 500 (clamped to 200), 73.
    let expected_names: Vec<String> = expected_main.iter().map(|(n, _)| n.clone()).collect();
    for limit in [0u32, 73, 200, 500] {
        let (rows, pages, _) = walk_object_scan(&mut client, "ns-b", None, "", limit);
        let got_names: Vec<String> = rows.into_iter().map(|e| e.name).collect();
        assert_eq!(got_names, expected_names, "mismatch at limit={limit}");
        if limit == 500 || limit == 0 {
            // 4600 / 200 = exactly 23 pages (verifies clamp to 200 and exact-multiple done=true).
            assert_eq!(pages, 23, "expected 23 pages at limit={limit}");
        }
    }

    // Small page size (1 and 7) on a prefix subset ("aa/").
    let aa_expected: Vec<String> = (0..20).map(|i| format!("aa/{i:04}")).collect();
    for limit in [1u32, 7, 20] {
        let (rows, pages, _) = walk_object_scan(&mut client, "ns-b", None, "aa/", limit);
        let got: Vec<String> = rows.into_iter().map(|e| e.name).collect();
        assert_eq!(got, aa_expected, "aa/ mismatch at limit={limit}");
        if limit == 20 {
            assert_eq!(pages, 1, "exact-multiple page must set done=true");
        }
    }

    // Start, middle, end, and max-UTF-8 prefixes.
    for (prefix, want_count) in [
        ("aa/", 20usize),
        ("mid/044", 100),
        ("zz/", 50),
        (max_utf8_prefix, 30),
    ] {
        let (rows, _, _) = walk_object_scan(&mut client, "ns-b", None, prefix, 17);
        let want: Vec<String> = expected_main
            .iter()
            .filter(|(n, _)| n.starts_with(prefix))
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(want.len(), want_count);
        let got: Vec<String> = rows.into_iter().map(|e| e.name).collect();
        assert_eq!(got, want, "prefix {prefix:?} mismatch");
    }

    // Cursor edge cases: after_name < prefix still starts at prefix; after_name == existing
    // excludes that exact name (strictly >); after_name past prefix returns done=true & empty.
    let p_before = client
        .object_scan("ns-b", None, "zz/", Some("aa/0000"), 5)
        .unwrap();
    assert_eq!(p_before.entries[0].name, "zz/0000");

    let p_exact = client
        .object_scan("ns-b", None, "aa/", Some("aa/0005"), 3)
        .unwrap();
    let got_exact: Vec<&str> = p_exact.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(got_exact, vec!["aa/0006", "aa/0007", "aa/0008"]);

    let p_past = client
        .object_scan("ns-b", None, "aa/", Some("mid/00000"), 10)
        .unwrap();
    assert!(p_past.done);
    assert!(p_past.entries.is_empty());

    // Kind filter rejecting > MAX_OBJECT_SCAN_EXAMINED (4096) names in a row:
    // "mid/" starts with 4300 Counters followed by 100 Dicts, 50 Queues, 50 Rings.
    const { assert!(4_300 > MAX_OBJECT_SCAN_EXAMINED) };
    let first = client
        .object_scan("ns-b", Some(ObjectKind::Dict), "mid/", None, 50)
        .unwrap();
    assert!(first.entries.is_empty());
    assert!(!first.done);
    assert_eq!(
        first.cursor,
        format!("mid/{:05}", MAX_OBJECT_SCAN_EXAMINED - 1),
        "a page examines exactly MAX_OBJECT_SCAN_EXAMINED names"
    );
    let (mid_dicts, pages, empty_pages) =
        walk_object_scan(&mut client, "ns-b", Some(ObjectKind::Dict), "mid/", 50);
    assert!(
        empty_pages >= 1,
        "kind filter over 4300 non-matching names must produce at least one empty page with done=false (pages={pages})"
    );
    let want_mid_dicts: Vec<String> = (4_300..4_400).map(|i| format!("mid/{i:05}")).collect();
    let got_mid_dicts: Vec<String> = mid_dicts.into_iter().map(|e| e.name).collect();
    assert_eq!(got_mid_dicts, want_mid_dicts);

    // The examined cap reached exactly on the last name of the range: nothing follows, so the
    // page is the last one. With one more name it is not, and the next page is empty and done.
    let cap_name = |i: usize| format!("c/{i:05}");
    for i in 0..MAX_OBJECT_SCAN_EXAMINED {
        client
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "ns-cap",
                cap_name(i),
            ))
            .unwrap();
    }
    let at_cap = client
        .object_scan("ns-cap", Some(ObjectKind::Dict), "c/", None, 50)
        .unwrap();
    assert!(at_cap.entries.is_empty());
    assert!(at_cap.done);
    assert_eq!(at_cap.cursor, cap_name(MAX_OBJECT_SCAN_EXAMINED - 1));

    client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "ns-cap",
            cap_name(MAX_OBJECT_SCAN_EXAMINED),
        ))
        .unwrap();
    let past_cap = client
        .object_scan("ns-cap", Some(ObjectKind::Dict), "c/", None, 50)
        .unwrap();
    assert!(past_cap.entries.is_empty());
    assert!(!past_cap.done);
    assert_eq!(past_cap.cursor, cap_name(MAX_OBJECT_SCAN_EXAMINED - 1));
    let last = client
        .object_scan(
            "ns-cap",
            Some(ObjectKind::Dict),
            "c/",
            Some(&past_cap.cursor),
            50,
        )
        .unwrap();
    assert!(last.entries.is_empty());
    assert!(last.done);
    assert_eq!(last.cursor, cap_name(MAX_OBJECT_SCAN_EXAMINED));

    srv.shutdown();
}

#[test]
fn object_scan_respects_frame_cap() {
    let (srv, mut client) = spawn_in_memory_server();
    // 20 objects with 1,000,000-byte names (~20 MiB total > 16 MiB MAX_DATA_FRAME_LEN).
    // 15 rows + 1 MiB cursor = ~16,000,339 bytes <= 16 MiB; 16 rows would exceed 16 MiB.
    let pad = "x".repeat(999_990);
    let mut expected = Vec::new();
    for i in 0..20usize {
        let name = format!("big-{i:04}-{pad}");
        client
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "ns-big",
                &name,
            ))
            .unwrap();
        expected.push(name);
    }

    let first = client
        .object_scan("ns-big", None, "", None, 200)
        .expect("first frame-capped page");
    assert!(
        !first.done,
        "20 x 1MB names must stop early before MAX_DATA_FRAME_LEN"
    );
    assert!(
        !first.entries.is_empty() && first.entries.len() < 20,
        "expected partial page, got {}",
        first.entries.len()
    );

    let (all, pages, _) = walk_object_scan(&mut client, "ns-big", None, "", 200);
    assert!(pages >= 2);
    let got: Vec<String> = all.into_iter().map(|e| e.name).collect();
    assert_eq!(got, expected);

    srv.shutdown();
}

#[test]
fn object_scan_counts_agree_and_do_not_mutate_queue() {
    let clock = Arc::new(ManualClock::new(10_000));
    let dir = TempDirGuard::new("scan-counts");
    let log =
        Arc::new(LocalWalDataLog::open(dir.path(), DurabilityMode::WalBuffered).expect("open wal"));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .expect("open svc"),
    );
    let (srv, mut client) = serve_and_connect(svc);

    // Populate one object of every kind in "ns-counts".
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns-counts",
            "01-dict",
        ))
        .unwrap();
    client
        .dict_put(
            dict.object_id,
            &[
                (&b"k1"[..], &b"v1"[..]),
                (&b"k2"[..], &b"v2"[..]),
                (&b"k3"[..], &b"v3"[..]),
            ],
            false,
        )
        .unwrap();
    client
        .dict_delete(dict.object_id, &[&b"k2"[..]], false)
        .unwrap(); // 2 live keys + 1 tombstone

    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ns-counts", "02-ring");
    ring_req.capacity = 3;
    let ring = client.create_or_open(&ring_req).unwrap();
    client
        .ring_append_batch(
            ring.object_id,
            &[&b"r1"[..], &b"r2"[..], &b"r3"[..], &b"r4"[..], &b"r5"[..]],
            false,
        )
        .unwrap(); // 3 retained entries

    // Two identical queues: q_scanned (inspected by ObjectScan) and q_control (in another
    // namespace, never touched by ObjectScan).
    let q_scanned = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "ns-counts",
            "03-queue",
        ))
        .unwrap();
    let q_control = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "ns-control",
            "03-queue",
        ))
        .unwrap();

    for qid in [q_scanned.object_id, q_control.object_id] {
        // 1: in-flight with vis_timeout=500, max_wait=400 (visibility expires AND max_wait expires at 10_500 -> dropped)
        client
            .queue_put_batch_with_max_wait(qid, &[&b"if-exp-drop"[..]], 400, false)
            .unwrap();
        let d1 = client.queue_get(qid, "c1", 1, 0, 500, false).unwrap();
        assert_eq!(d1.len(), 1);
        // 2: in-flight with vis_timeout=500, max_wait=5000 (visibility expires at 10_500 -> requeued, still counted)
        client
            .queue_put_batch_with_max_wait(qid, &[&b"if-requeue"[..]], 5_000, false)
            .unwrap();
        let d2 = client.queue_get(qid, "c2", 1, 0, 500, false).unwrap();
        assert_eq!(d2.len(), 1);
        // 3: in-flight with vis_timeout=5000, max_wait=400 (still in-flight at 10_500 -> stays counted)
        client
            .queue_put_batch_with_max_wait(qid, &[&b"if-alive"[..]], 400, false)
            .unwrap();
        let d3 = client.queue_get(qid, "c3", 1, 0, 5_000, false).unwrap();
        assert_eq!(d3.len(), 1);
        // 4 & 5: waiting with max_wait=300 (expired-but-unswept at 10_500)
        client
            .queue_put_batch_with_max_wait(
                qid,
                &[&b"wait-exp-1"[..], &b"wait-exp-2"[..]],
                300,
                false,
            )
            .unwrap();
        // 6 & 7: waiting with no max_wait (live at 10_500)
        client
            .queue_put_batch_with_max_wait(
                qid,
                &[&b"wait-live-1"[..], &b"wait-live-2"[..]],
                0,
                false,
            )
            .unwrap();
    }

    let counter = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "ns-counts",
            "04-counter",
        ))
        .unwrap();
    client.counter_add(counter.object_id, 42, false).unwrap();
    let lock = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "ns-counts",
            "05-lock",
        ))
        .unwrap();
    let _ = client
        .lock_acquire(lock.object_id, "h1", LockMode::Exclusive, 60_000, 0)
        .unwrap();
    let _rlock = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            "ns-counts",
            "06-rlock",
        ))
        .unwrap();
    let _rwlock = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RWLock,
            "ns-counts",
            "07-rwlock",
        ))
        .unwrap();
    let fut = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "ns-counts",
            "08-future",
        ))
        .unwrap();
    client
        .future_resolve(fut.object_id, fut.write_token, false, 0, b"done")
        .unwrap();

    // Advance clock to 10_500: waiting messages 4 & 5 are expired-but-unswept, in-flight 1's
    // visibility+wait expired (dropped), in-flight 2's visibility expired (requeued), in-flight 3
    // still in-flight, waiting 6 & 7 live => 4 live messages total.
    clock.set_ms(10_500);

    // Run ObjectScan multiple times at t=10_500 BEFORE any QueueStats or QueueGet.
    let scan_1 = client
        .object_scan("ns-counts", None, "", None, 200)
        .unwrap();
    let scan_2 = client
        .object_scan("ns-counts", None, "", None, 200)
        .unwrap();
    assert_eq!(scan_1, scan_2);
    assert!(scan_1.done);
    assert_eq!(scan_1.entries.len(), 8);

    // Proof that ObjectScan did NOT sweep or advance max_reaped_ms on q_scanned:
    // Step clock back to 10_100 (before any expiry); if ObjectScan had mutated q_scanned at
    // 10_500, tombstones and max_reaped_ms would persist and q_scanned would disagree with
    // q_control when we check stats at 10_100.
    clock.set_ms(10_100);
    let pre_stats_scanned = client.queue_stats(q_scanned.object_id).unwrap();
    let pre_stats_control = client.queue_stats(q_control.object_id).unwrap();
    assert_eq!(
        pre_stats_scanned, pre_stats_control,
        "ObjectScan must not sweep or mutate queue state"
    );
    assert_eq!(pre_stats_scanned.total_expired, 0);
    assert_eq!(pre_stats_scanned.queued + pre_stats_scanned.in_flight, 7);

    // Now advance back to 10_500 and verify ObjectScan's counts agree with DictLen, QueueStats,
    // and RingStats at the exact same moment, and subsequent QueueGet delivery order matches
    // q_control identically.
    clock.set_ms(10_500);
    let dict_len = client.dict_len(dict.object_id, false).unwrap();
    let ring_stats = client.ring_stats(ring.object_id).unwrap();
    let q_stats_scanned = client.queue_stats(q_scanned.object_id).unwrap();
    let q_stats_control = client.queue_stats(q_control.object_id).unwrap();
    assert_eq!(q_stats_scanned, q_stats_control);

    let counts: HashMap<String, u64> = scan_1
        .entries
        .iter()
        .map(|e| (e.name.clone(), e.count))
        .collect();
    assert_eq!(counts["01-dict"], dict_len);
    assert_eq!(counts["01-dict"], 2);
    assert_eq!(counts["02-ring"], ring_stats.len);
    assert_eq!(counts["02-ring"], 3);
    assert_eq!(
        counts["03-queue"],
        q_stats_scanned.queued + q_stats_scanned.in_flight
    );
    assert_eq!(counts["03-queue"], 4);
    assert_eq!(counts["04-counter"], 0);
    assert_eq!(counts["05-lock"], 0);
    assert_eq!(counts["06-rlock"], 0);
    assert_eq!(counts["07-rwlock"], 0);
    assert_eq!(counts["08-future"], 0);

    // Drain both queues via QueueGet and verify identical delivery order, seqs, attempts, payloads.
    let got_scanned = client
        .queue_get(q_scanned.object_id, "drain", 10, 0, 60_000, false)
        .unwrap();
    let got_control = client
        .queue_get(q_control.object_id, "drain", 10, 0, 60_000, false)
        .unwrap();
    let norm = |v: &[rvisor_infra_data::QueueDelivery]| {
        v.iter()
            .map(|d| (d.seq, d.attempts, d.payload.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(norm(&got_scanned), norm(&got_control));
    assert_eq!(got_scanned.len(), 3); // if-requeue + wait-live-1 + wait-live-2 (if-alive still in flight)

    srv.shutdown();
}

#[test]
fn object_scan_walk_guarantee_under_concurrent_churn() {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;

    let (srv, mut setup) = spawn_in_memory_server();
    let addr = srv.bound_addr().clone();

    let mut stable: HashSet<String> = HashSet::new();
    for i in 0..300usize {
        let name = format!("item-{i:04}-stable");
        setup
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "ns-churn",
                &name,
            ))
            .unwrap();
        stable.insert(name);
    }
    let churn_pool: Vec<String> = (0..300usize)
        .map(|i| format!("item-{i:04}-churn"))
        .collect();
    let churn_set: HashSet<String> = churn_pool.iter().cloned().collect();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let addr_w = addr.clone();
    let churn_w = churn_pool.clone();

    let writer = thread::spawn(move || {
        let mut cli = DataClient::connect(&addr_w).expect("writer connect");
        let mut live: Vec<Option<u64>> = vec![None; churn_w.len()];
        let mut state: u64 = 0x5EED_CAFE_1234_5678;
        for _iter in 0..2_000 {
            if stop_w.load(Ordering::Relaxed) {
                break;
            }
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let idx = (state as usize) % churn_w.len();
            if let Some(oid) = live[idx].take() {
                let _ = cli.delete_object(oid);
            } else if let Ok(resp) = cli.create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "ns-churn",
                &churn_w[idx],
            )) {
                live[idx] = Some(resp.object_id);
            }
        }
    });

    let mut reader = DataClient::connect(&addr).expect("reader connect");
    for limit in [13u32, 29, 50, 17, 200] {
        let (rows, _, _) = walk_object_scan(&mut reader, "ns-churn", None, "", limit);
        let mut seen = HashSet::with_capacity(rows.len());
        for w in rows.windows(2) {
            assert!(
                w[0].name < w[1].name,
                "walk must be strictly ascending: {:?} vs {:?}",
                w[0].name,
                w[1].name
            );
        }
        for e in &rows {
            assert!(
                seen.insert(e.name.clone()),
                "duplicate object {:?} in walk",
                e.name
            );
            assert!(
                stable.contains(&e.name) || churn_set.contains(&e.name),
                "unexpected object {:?}",
                e.name
            );
        }
        for s in &stable {
            assert!(
                seen.contains(s),
                "stable object {s:?} missing from concurrent walk (limit={limit})"
            );
        }
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer thread");
    srv.shutdown();
}

#[test]
fn open_object_and_object_scan_survive_wal_replay_and_snapshot_restore() {
    let dir = TempDirGuard::new("scan-wal-snap");
    let log =
        Arc::new(LocalWalDataLog::open(dir.path(), DurabilityMode::WalBuffered).expect("open wal"));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open svc"),
    );
    let (srv, mut client) = serve_and_connect(Arc::clone(&svc));

    let d1 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns-pers",
            "alpha",
        ))
        .unwrap();
    client
        .dict_put(
            d1.object_id,
            &[(&b"a"[..], &b"1"[..]), (&b"b"[..], &b"2"[..])],
            true,
        )
        .unwrap();
    let q1 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "ns-pers",
            "beta",
        ))
        .unwrap();
    client
        .queue_put_batch(q1.object_id, &[&b"m1"[..], &b"m2"[..], &b"m3"[..]], true)
        .unwrap();
    let r1 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "ns-pers",
            "gamma",
        ))
        .unwrap();
    client
        .ring_append_batch(r1.object_id, &[&b"e1"[..]], true)
        .unwrap();
    let del = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "ns-pers",
            "deleted",
        ))
        .unwrap();
    assert!(client.delete_object(del.object_id).unwrap());

    let before_open_d1 = client.open_object("ns-pers", "alpha", None).unwrap();
    let before_open_q1 = client
        .open_object("ns-pers", "beta", Some(ObjectKind::Queue))
        .unwrap();
    let (before_scan, _, _) = walk_object_scan(&mut client, "ns-pers", None, "", 2);
    assert_eq!(before_scan.len(), 3);
    assert_eq!(before_scan[0].count, 2);
    assert_eq!(before_scan[1].count, 3);
    assert_eq!(before_scan[2].count, 1);

    let snap_bytes = svc
        .encode_snapshot(0, rvisor_protocol::LeaderTerm(0))
        .expect("encode snapshot");

    drop(client);
    srv.shutdown();
    drop(svc);

    // 1. WAL replay into a fresh DataService.
    let log2 = Arc::new(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalBuffered).expect("reopen wal"),
    );
    let svc_wal = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log2,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("reopen svc"),
    );
    let (srv_wal, mut cli_wal) = serve_and_connect(svc_wal);
    assert_eq!(
        cli_wal.open_object("ns-pers", "alpha", None).unwrap(),
        before_open_d1
    );
    assert_eq!(
        cli_wal
            .open_object("ns-pers", "beta", Some(ObjectKind::Queue))
            .unwrap(),
        before_open_q1
    );
    assert_eq!(
        cli_wal
            .open_object("ns-pers", "deleted", None)
            .unwrap_err()
            .status_code(),
        StatusCode::NotFound
    );
    let (wal_scan, _, _) = walk_object_scan(&mut cli_wal, "ns-pers", None, "", 2);
    assert_eq!(wal_scan, before_scan);
    srv_wal.shutdown();

    // 2. Snapshot restore into a fresh in-memory DataService.
    let svc_snap = Arc::new(DataService::in_memory());
    svc_snap
        .restore_snapshot(&snap_bytes)
        .expect("restore snapshot");
    let (srv_snap, mut cli_snap) = serve_and_connect(svc_snap);
    assert_eq!(
        cli_snap.open_object("ns-pers", "alpha", None).unwrap(),
        before_open_d1
    );
    assert_eq!(
        cli_snap
            .open_object("ns-pers", "beta", Some(ObjectKind::Queue))
            .unwrap(),
        before_open_q1
    );
    assert_eq!(
        cli_snap
            .open_object("ns-pers", "deleted", None)
            .unwrap_err()
            .status_code(),
        StatusCode::NotFound
    );
    let (snap_scan, _, _) = walk_object_scan(&mut cli_snap, "ns-pers", None, "", 2);
    assert_eq!(snap_scan, before_scan);
    srv_snap.shutdown();
}

#[test]
fn opcodes_without_an_object_id_are_classified_without_an_object_lookup() {
    let svc = DataService::in_memory();
    let payload = [0u8; 16];
    for opcode in [
        Opcode::SessionOpenFenced,
        Opcode::CloseSession,
        Opcode::ListObjects,
    ] {
        assert!(svc.may_block_or_slow_op(opcode, 0, &payload), "{opcode:?}");
    }
    for opcode in [
        Opcode::Ping,
        Opcode::HeartbeatSession,
        Opcode::OpenObject,
        Opcode::ObjectScan,
    ] {
        assert!(!svc.may_block_or_slow_op(opcode, 0, &payload), "{opcode:?}");
    }
}

fn walk_queue_peek(
    client: &mut DataClient,
    oid: u64,
    limit: u32,
    preview_bytes: u32,
    stale_ok: bool,
) -> (u64, u64, Vec<QueuePeekEntry>, usize) {
    let mut after = None;
    let mut all = Vec::new();
    let mut pages = 0usize;
    let mut last_counts;
    loop {
        let resp = client
            .queue_peek(oid, after, limit, preview_bytes, stale_ok)
            .expect("queue_peek");
        pages += 1;
        last_counts = (resp.queued, resp.in_flight);
        if let Some(prev) = after
            && let Some(first) = resp.entries.first()
        {
            assert!(
                first.seq > prev,
                "cursor did not advance strictly: first.seq={} <= after={prev}",
                first.seq
            );
        }
        for win in resp.entries.windows(2) {
            assert!(
                win[0].seq < win[1].seq,
                "entries not strictly ascending: {} >= {}",
                win[0].seq,
                win[1].seq
            );
        }
        if let Some(last) = resp.entries.last() {
            after = Some(last.seq);
        }
        assert!(
            resp.done || !resp.entries.is_empty(),
            "queue_peek returned done=false with no cursor progress"
        );
        all.extend(resp.entries);
        if resp.done {
            break;
        }
    }
    (last_counts.0, last_counts.1, all, pages)
}

#[test]
fn queue_peek_paged_walk_previews_and_stats_match() {
    for single_reader in [false, true] {
        let clock = Arc::new(ManualClock::new(100_000));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                clock.clone(),
            )
            .unwrap(),
        );
        let (_srv, mut client) = serve_and_connect(svc);
        let mut req = CreateOrOpenReq::named(
            ObjectKind::Queue,
            "peek-walk",
            if single_reader { "sr" } else { "mr" },
        );
        if single_reader {
            req.obj_flags = OBJ_FLAG_SINGLE_READER;
        }
        let oid = client.create_or_open(&req).unwrap().object_id;

        // Empty queue returns done=true and zero counts matching QueueStats.
        let empty = client.queue_peek(oid, None, 0, 64, false).unwrap();
        assert!(empty.done);
        assert!(empty.entries.is_empty());
        let st_empty = client.queue_stats(oid).unwrap();
        assert_eq!(
            (empty.queued, empty.in_flight),
            (st_empty.queued, st_empty.in_flight)
        );

        // Seed 2,400 messages with varied body sizes (0, 16, 64, 512 bytes) across 24 batches.
        let total = 2_400usize;
        let mut expected_bodies: Vec<Vec<u8>> = Vec::with_capacity(total);
        for chunk_start in (0..total).step_by(100) {
            let mut batch = Vec::with_capacity(100);
            for i in chunk_start..(chunk_start + 100) {
                let len = [0usize, 16, 64, 512][i % 4];
                let mut body = vec![((i * 13) & 0xFF) as u8; len];
                if len >= 8 {
                    body[..8].copy_from_slice(&(i as u64).to_le_bytes());
                }
                expected_bodies.push(body.clone());
                batch.push(body);
            }
            client.queue_put_batch(oid, &batch, false).unwrap();
            clock.advance_ms(10);
        }

        let st = client.queue_stats(oid).unwrap();
        assert_eq!((st.queued, st.in_flight), (total as u64, 0));

        // Walk with multiple page sizes, including 0 (server max 200) and > 200 (clamped to 200),
        // and preview sizes 0, smaller than body (10), equal (64), larger (1024), and > max (8192).
        for &(limit, preview_bytes) in &[(17u32, 0u32), (100, 10), (200, 64), (0, 512), (500, 8192)]
        {
            let effective_lim = if limit == 0 {
                MAX_QUEUE_PEEK_LIMIT
            } else {
                limit.min(MAX_QUEUE_PEEK_LIMIT)
            } as usize;
            let effective_preview = preview_bytes.min(MAX_QUEUE_PEEK_PREVIEW_BYTES) as usize;

            let (q, inf, entries, pages) =
                walk_queue_peek(&mut client, oid, limit, preview_bytes, false);
            assert_eq!((q, inf), (st.queued, st.in_flight));
            assert_eq!(entries.len(), total);
            assert_eq!(pages, total.div_ceil(effective_lim));

            for (idx, entry) in entries.iter().enumerate() {
                assert_eq!(entry.seq, idx as u64);
                assert_eq!(entry.state, QueuePeekState::Waiting);
                assert_eq!(entry.attempts, 0);
                assert!(entry.age_ms.is_some());
                assert_eq!(entry.expire_at_ms, 0);
                assert_eq!(entry.visible_at_ms, 0);
                assert!(entry.consumer_id.is_empty());
                let body = &expected_bodies[idx];
                assert_eq!(entry.body_len, body.len() as u64);
                let take = effective_preview.min(body.len());
                assert_eq!(entry.preview, &body[..take]);
            }
        }

        // Exact-multiple single-page check: walking from seq 2199 with limit=200 returns 200 items
        // and done=true immediately.
        let tail = client.queue_peek(oid, Some(2_199), 200, 32, false).unwrap();
        assert!(tail.done);
        assert_eq!(tail.entries.len(), 200);
        assert_eq!(tail.entries[0].seq, 2_200);
        assert_eq!(tail.entries[199].seq, 2_399);
    }
}

#[test]
fn queue_peek_states_leases_nacks_and_lease_expiry() {
    let clock = Arc::new(ManualClock::new(50_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap(),
    );
    let (_srv, mut client) = serve_and_connect_no_reaper(svc);
    let oid = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "peek-states",
            "q",
        ))
        .unwrap()
        .object_id;

    // Put 5 messages at t=50_000 (seq 0..5).
    for i in 0..5u32 {
        client
            .queue_put_batch(oid, &[format!("m{i}")], false)
            .unwrap();
        clock.advance_ms(100);
    }
    // Clock is now 50_500. Claim seq 0,1 for worker-a (vis 1_000 -> 51_500) and seq 2 for worker-b (vis 400 -> 50_900).
    let d_a = client
        .queue_get(oid, "worker-a", 2, 0, 1_000, false)
        .unwrap();
    let d_b = client.queue_get(oid, "worker-b", 1, 0, 400, false).unwrap();
    assert_eq!(d_a.len(), 2);
    assert_eq!(d_b.len(), 1);

    clock.advance_ms(50); // t=50_550
    let page = client.queue_peek(oid, None, 10, 64, false).unwrap();
    assert!(page.done);
    assert_eq!((page.queued, page.in_flight), (2, 3));
    assert_eq!(page.entries.len(), 5);

    assert_eq!(page.entries[0].seq, 0);
    assert_eq!(page.entries[0].state, QueuePeekState::InFlight);
    assert_eq!(page.entries[0].consumer_id, "worker-a");
    assert_eq!(page.entries[0].visible_at_ms, 51_500);
    assert_eq!(page.entries[0].attempts, 1);
    assert_eq!(page.entries[0].age_ms, Some(550));

    assert_eq!(page.entries[1].seq, 1);
    assert_eq!(page.entries[1].state, QueuePeekState::InFlight);
    assert_eq!(page.entries[1].consumer_id, "worker-a");
    assert_eq!(page.entries[1].visible_at_ms, 51_500);
    assert_eq!(page.entries[1].attempts, 1);

    assert_eq!(page.entries[2].seq, 2);
    assert_eq!(page.entries[2].state, QueuePeekState::InFlight);
    assert_eq!(page.entries[2].consumer_id, "worker-b");
    assert_eq!(page.entries[2].visible_at_ms, 50_900);
    assert_eq!(page.entries[2].attempts, 1);

    assert_eq!(page.entries[3].seq, 3);
    assert_eq!(page.entries[3].state, QueuePeekState::Waiting);
    assert!(page.entries[3].consumer_id.is_empty());
    assert_eq!(page.entries[3].visible_at_ms, 0);
    assert_eq!(page.entries[3].attempts, 0);

    // Nack seq 1: returns to front of ready (delivery order: 1, 3, 4), but peek shows it at seq=1
    // as Waiting with attempts=1, empty consumer_id, visible_at_ms=0.
    assert_eq!(client.queue_nack(oid, &[d_a[1].delivery_id]).unwrap(), 1);
    let page = client.queue_peek(oid, None, 10, 64, false).unwrap();
    assert_eq!((page.queued, page.in_flight), (3, 2));
    assert_eq!(page.entries[1].seq, 1);
    assert_eq!(page.entries[1].state, QueuePeekState::Waiting);
    assert_eq!(page.entries[1].attempts, 1);
    assert_eq!(page.entries[1].visible_at_ms, 0);
    assert!(page.entries[1].consumer_id.is_empty());

    // Advance clock to t=51_000 (past worker-b's lease at 50_900, before worker-a's 51_500)
    // WITHOUT calling stats/get/tick: peek reports seq=2 as Waiting with attempts=1 at seq=2!
    clock.set_ms(51_000);
    let page = client.queue_peek(oid, None, 10, 64, false).unwrap();
    assert_eq!((page.queued, page.in_flight), (4, 1));
    assert_eq!(page.entries[0].state, QueuePeekState::InFlight);
    assert_eq!(page.entries[2].seq, 2);
    assert_eq!(page.entries[2].state, QueuePeekState::Waiting);
    assert_eq!(page.entries[2].attempts, 1);
    assert_eq!(page.entries[2].visible_at_ms, 0);
    assert!(page.entries[2].consumer_id.is_empty());

    // Stats at the exact same moment agrees with peek's counts.
    let st = client.queue_stats(oid).unwrap();
    assert_eq!((st.queued, st.in_flight), (4, 1));

    // Re-deliver seq=2 (earliest-expired sits at front of ready) and verify attempts=2 in both get and peek.
    let redel = client
        .queue_get(oid, "worker-c", 1, 0, 1_000, false)
        .unwrap();
    assert_eq!(redel.len(), 1);
    assert_eq!(redel[0].seq, 2);
    assert_eq!(redel[0].attempts, 2);
    let page = client.queue_peek(oid, Some(1), 2, 64, false).unwrap();
    assert_eq!(page.entries[0].seq, 2);
    assert_eq!(page.entries[0].state, QueuePeekState::InFlight);
    assert_eq!(page.entries[0].attempts, 2);
    assert_eq!(page.entries[0].consumer_id, "worker-c");
}

#[test]
fn queue_peek_non_interference_randomized_twin_queues() {
    const SEED: u64 = 0x71B1_0EED_0000_2026;
    for single_reader in [false, true] {
        let mut rng = SEED ^ u64::from(single_reader);
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let clock_a = Arc::new(ManualClock::new(20_000));
        let clock_b = Arc::new(ManualClock::new(20_000));
        let svc_a = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                clock_a.clone(),
            )
            .unwrap(),
        );
        let svc_b = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                clock_b.clone(),
            )
            .unwrap(),
        );
        let (_srv_a, mut cli_a) = serve_and_connect_no_reaper(svc_a);
        let (_srv_b, mut cli_b) = serve_and_connect_no_reaper(svc_b);

        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "twin", "q");
        if single_reader {
            req.obj_flags = OBJ_FLAG_SINGLE_READER;
        }
        let q_a = cli_a.create_or_open(&req).unwrap().object_id;
        let q_b = cli_b.create_or_open(&req).unwrap().object_id;

        let mut dids_a: Vec<u64> = Vec::new();
        let mut dids_b: Vec<u64> = Vec::new();

        for step in 0..200u64 {
            match next_u64() % 6 {
                0 | 1 => {
                    // Put batch with optional max_wait_ms.
                    let n = (next_u64() % 4 + 1) as usize;
                    let wait = match next_u64() % 4 {
                        0 => 0,
                        1 => 120,
                        2 => 450,
                        _ => 2_000,
                    };
                    let payloads: Vec<Vec<u8>> = (0..n)
                        .map(|j| format!("s{step}-i{j}-payload").into_bytes())
                        .collect();
                    let ra = cli_a
                        .queue_put_batch_with_max_wait(q_a, &payloads, wait, false)
                        .unwrap();
                    let rb = cli_b
                        .queue_put_batch_with_max_wait(q_b, &payloads, wait, false)
                        .unwrap();
                    assert_eq!(ra, rb, "step {step} put resp diverged (sr={single_reader})");
                }
                2 => {
                    // Get with visibility timeout.
                    let n = (next_u64() % 3 + 1) as u32;
                    let vis = if next_u64() % 2 == 0 { 250 } else { 900 };
                    let auto_ack = next_u64() % 4 == 0;
                    let cid = format!("c-{}", next_u64() % 4);
                    let ga = cli_a.queue_get(q_a, &cid, n, 0, vis, auto_ack).unwrap();
                    let gb = cli_b.queue_get(q_b, &cid, n, 0, vis, auto_ack).unwrap();
                    assert_eq!(ga, gb, "step {step} get diverged (sr={single_reader})");
                    for d in &ga {
                        if d.delivery_id != 0 {
                            dids_a.push(d.delivery_id);
                        }
                    }
                    for d in &gb {
                        if d.delivery_id != 0 {
                            dids_b.push(d.delivery_id);
                        }
                    }
                }
                3 => {
                    // Ack one tracked delivery.
                    if !dids_a.is_empty() {
                        let idx = (next_u64() as usize) % dids_a.len();
                        let da = dids_a.swap_remove(idx);
                        let db = dids_b.swap_remove(idx);
                        assert_eq!(da, db);
                        let aa = cli_a.queue_ack(q_a, &[da], false).unwrap();
                        let ab = cli_b.queue_ack(q_b, &[db], false).unwrap();
                        assert_eq!(aa, ab, "step {step} ack diverged");
                    }
                }
                4 => {
                    // Nack one tracked delivery.
                    if !dids_a.is_empty() {
                        let idx = (next_u64() as usize) % dids_a.len();
                        let da = dids_a.swap_remove(idx);
                        let db = dids_b.swap_remove(idx);
                        assert_eq!(da, db);
                        let na = cli_a.queue_nack(q_a, &[da]).unwrap();
                        let nb = cli_b.queue_nack(q_b, &[db]).unwrap();
                        assert_eq!(na, nb, "step {step} nack diverged");
                    }
                }
                _ => {
                    // Advance both clocks identically (drives lease and max-wait expiry).
                    let dt = 40 + (next_u64() % 220);
                    clock_a.advance_ms(dt);
                    clock_b.advance_ms(dt);
                }
            }

            // Exhaustively peek ONLY queue B between every step (various page sizes and previews).
            let lim = [1u32, 3, 7, 25][(step as usize) % 4];
            let prev = [0u32, 5, 64][(step as usize) % 3];
            let (pq, pi, entries, _) = walk_queue_peek(&mut cli_b, q_b, lim, prev, false);
            assert_eq!(entries.len() as u64, pq + pi);

            // Every 5th step (not every step, so unswept periods are also exercised), compare
            // QueueStats on both queues identically and assert peek counts matched.
            if step % 5 == 0 {
                let st_a = cli_a.queue_stats(q_a).unwrap();
                let st_b = cli_b.queue_stats(q_b).unwrap();
                assert_eq!(
                    st_a, st_b,
                    "step {step} stats diverged (sr={single_reader}, seed={SEED})"
                );
                assert_eq!((pq, pi), (st_b.queued, st_b.in_flight));
            }
        }

        // Drain both queues completely at the end and verify identical deliveries & final stats.
        clock_a.advance_ms(10_000);
        clock_b.advance_ms(10_000);
        let drain_a = cli_a.queue_get(q_a, "final", 500, 0, 1_000, true).unwrap();
        let drain_b = cli_b.queue_get(q_b, "final", 500, 0, 1_000, true).unwrap();
        assert_eq!(drain_a, drain_b);
        assert_eq!(
            cli_a.queue_stats(q_a).unwrap(),
            cli_b.queue_stats(q_b).unwrap()
        );
    }
}

#[test]
fn queue_peek_unswept_expired_absent_and_no_sweep() {
    let clock = Arc::new(ManualClock::new(10_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap(),
    );
    let (_srv, mut client) = serve_and_connect_no_reaper(svc);
    let oid = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "peek-exp",
            "unswept",
        ))
        .unwrap()
        .object_id;

    // seq=0 expires at 10_100; seq=1 has no limit; seq=2 expires at 10_100; seq=3 expires at 15_000.
    client
        .queue_put_batch_with_max_wait(oid, &[b"exp-0"], 100, false)
        .unwrap();
    client
        .queue_put_batch_with_max_wait(oid, &[b"keep-1"], 0, false)
        .unwrap();
    client
        .queue_put_batch_with_max_wait(oid, &[b"exp-2"], 100, false)
        .unwrap();
    client
        .queue_put_batch_with_max_wait(oid, &[b"long-3"], 5_000, false)
        .unwrap();

    // Advance past 10_100 without running stats/get/tick.
    clock.set_ms(10_200);
    let page = client.queue_peek(oid, None, 10, 64, false).unwrap();
    assert!(page.done);
    assert_eq!((page.queued, page.in_flight), (2, 0));
    let seqs: Vec<u64> = page.entries.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 3]);
    assert_eq!(page.entries[0].expire_at_ms, 0);
    assert_eq!(page.entries[1].expire_at_ms, 15_000);

    // Proof that peek did NOT sweep or mutate `total_expired` or `max_reaped_ms`:
    // stepping clock back to 10_050 (before 10_100) still finds all 4 messages live and
    // total_expired == 0! (If peek had swept, total_expired would be 2 and seq 0/2 gone.)
    clock.set_ms(10_050);
    let st_before = client.queue_stats(oid).unwrap();
    assert_eq!(st_before.total_expired, 0);
    assert_eq!(st_before.queued, 4);

    // Now advance to 10_200 and let stats sweep: total_expired becomes 2 and matches peek.
    clock.set_ms(10_200);
    let st_after = client.queue_stats(oid).unwrap();
    assert_eq!((st_after.queued, st_after.total_expired), (2, 2));
}

#[test]
fn queue_peek_concurrent_producers_consumers_and_walker() {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;

    for single_reader in [false, true] {
        let (_srv, mut setup) = spawn_in_memory_server();
        let addr = _srv.bound_addr().clone();
        let mut req = CreateOrOpenReq::named(
            ObjectKind::Queue,
            "peek-conc",
            if single_reader { "sr" } else { "mr" },
        );
        if single_reader {
            req.obj_flags = OBJ_FLAG_SINGLE_READER;
        }
        let oid = setup.create_or_open(&req).unwrap().object_id;

        // Seed 600 messages before starting concurrent producers/consumers.
        // On multi-reader: hold 150 of them in flight with a long lease so they are guaranteed
        // present throughout every walk; on single-reader: consumers stop once only >= 200
        // high-seq anchor messages remain or we bound total gets strictly below seeded count.
        let mut batch = Vec::with_capacity(600);
        for i in 0..600u32 {
            batch.push(format!("seed-{i:04}").into_bytes());
        }
        let seed_resp = setup.queue_put_batch(oid, &batch, false).unwrap();
        let anchor_seqs: HashSet<u64> = if !single_reader {
            let held = setup
                .queue_get(oid, "anchor-holder", 150, 0, 120_000, false)
                .unwrap();
            held.into_iter().map(|d| d.seq).collect()
        } else {
            // Consumers will consume at most 300 messages total, so seqs 350..600 stay waiting
            // in the queue for the entire test.
            (350..=seed_resp.last_seq).collect()
        };
        assert!(!anchor_seqs.is_empty());

        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();

        // 2 producer threads (bounded by stop flag).
        for tid in 0..2u32 {
            let addr_c = addr.clone();
            let stop_c = Arc::clone(&stop);
            handles.push(thread::spawn(move || {
                let mut cli = DataClient::connect(&addr_c).unwrap();
                let mut seq_i = 0u64;
                while !stop_c.load(Ordering::Relaxed) && seq_i < 2_000 {
                    let msg = format!("p{tid}-{seq_i}");
                    cli.queue_put_batch(oid, &[msg.as_bytes()], false).unwrap();
                    seq_i += 1;
                }
            }));
        }

        // 2 consumer threads (bounded by iteration count so anchor_seqs stay live).
        for tid in 0..2u32 {
            let addr_c = addr.clone();
            let stop_c = Arc::clone(&stop);
            handles.push(thread::spawn(move || {
                let mut cli = DataClient::connect(&addr_c).unwrap();
                let max_gets = if single_reader { 120 } else { 1_000 };
                for i in 0..max_gets {
                    if stop_c.load(Ordering::Relaxed) {
                        break;
                    }
                    let got = cli
                        .queue_get(oid, &format!("cons-{tid}"), 1, 0, 5_000, single_reader)
                        .unwrap();
                    if !single_reader && !got.is_empty() {
                        let did = got[0].delivery_id;
                        if i % 5 == 0 {
                            let _ = cli.queue_nack(oid, &[did]).unwrap();
                        } else {
                            let _ = cli.queue_ack(oid, &[did], false).unwrap();
                        }
                    }
                }
            }));
        }

        // Walker runs 20 full walks in small pages (limit=29).
        let mut walker = DataClient::connect(&addr).unwrap();
        for walk_idx in 0..20 {
            let (_, _, entries, _) = walk_queue_peek(&mut walker, oid, 29, 32, false);
            let mut seen = HashSet::with_capacity(entries.len());
            for e in &entries {
                assert!(
                    seen.insert(e.seq),
                    "walk {walk_idx} (sr={single_reader}): duplicate seq {}",
                    e.seq
                );
            }
            for &anchor in &anchor_seqs {
                assert!(
                    seen.contains(&anchor),
                    "walk {walk_idx} (sr={single_reader}): missing persistent anchor seq {anchor}"
                );
            }
        }

        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }
    }
}

#[test]
fn queue_peek_limits_frame_cap_spilled_range_and_errors() {
    use std::sync::atomic::AtomicUsize;

    struct CountingStore {
        inner: MemoryStore,
        get_calls: AtomicUsize,
        get_range_calls: AtomicUsize,
        get_range_bytes: AtomicUsize,
    }

    impl BlobStore for CountingStore {
        fn put(
            &self,
            id: &rvisor_blob::BlobId,
            data: &[u8],
        ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
            self.inner.put(id, data)
        }
        fn get(&self, id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
            self.get_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.get(id)
        }
        fn get_range(
            &self,
            id: &rvisor_blob::BlobId,
            offset: u64,
            len: usize,
        ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
            self.get_range_calls.fetch_add(1, Ordering::Relaxed);
            let out = self.inner.get_range(id, offset, len)?;
            self.get_range_bytes.fetch_add(out.len(), Ordering::Relaxed);
            Ok(out)
        }
        fn head(
            &self,
            id: &rvisor_blob::BlobId,
        ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
            self.inner.head(id)
        }
        fn delete(
            &self,
            id: &rvisor_blob::BlobId,
            expected_version: Option<&str>,
        ) -> Result<bool, rvisor_blob::BlobError> {
            self.inner.delete(id, expected_version)
        }
        fn list(
            &self,
            class: Option<rvisor_blob::BlobClass>,
        ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError>
        {
            self.inner.list(class)
        }
    }

    let store = Arc::new(CountingStore {
        inner: MemoryStore::new(),
        get_calls: AtomicUsize::new(0),
        get_range_calls: AtomicUsize::new(0),
        get_range_bytes: AtomicUsize::new(0),
    });
    let cfg = DataServiceConfig {
        blob_spill_threshold: 128,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            store.clone(),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let (_srv, mut client) = serve_and_connect(svc);

    // 1. Unknown object and wrong kind match QueueStats.
    let unknown_stats = client.queue_stats(999_999).unwrap_err();
    let unknown_peek = client.queue_peek(999_999, None, 10, 64, false).unwrap_err();
    assert_eq!(unknown_stats.status_code(), StatusCode::NotFound);
    assert_eq!(unknown_peek.status_code(), StatusCode::NotFound);

    for (kind, name) in [
        (ObjectKind::Dict, "d"),
        (ObjectKind::Counter, "c"),
        (ObjectKind::Ring, "r"),
    ] {
        let wrong_oid = client
            .create_or_open(&CreateOrOpenReq::named(kind, "peek-err", name))
            .unwrap()
            .object_id;
        assert_eq!(
            client.queue_stats(wrong_oid).unwrap_err().status_code(),
            StatusCode::KindMismatch
        );
        assert_eq!(
            client
                .queue_peek(wrong_oid, None, 10, 64, false)
                .unwrap_err()
                .status_code(),
            StatusCode::KindMismatch
        );
    }

    // 2. Spilled bodies are read strictly by range, never whole; preview_bytes clamps to 4096.
    let q_spill = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "peek-spill",
            "q",
        ))
        .unwrap()
        .object_id;
    let body0: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    let body1: Vec<u8> = (0..10_000u32).map(|i| ((i + 7) % 251) as u8).collect();
    client
        .queue_put_batch(q_spill, &[body0.as_slice(), body1.as_slice()], false)
        .unwrap();

    // preview_bytes = 0 reads 0 bytes from blob store.
    let p0 = client.queue_peek(q_spill, None, 10, 0, false).unwrap();
    assert_eq!(p0.entries.len(), 2);
    assert_eq!(p0.entries[0].body_len, 16_384);
    assert!(p0.entries[0].preview.is_empty());
    assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);
    assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 0);

    // preview_bytes = 10_000 clamps to MAX_QUEUE_PEEK_PREVIEW_BYTES (4096).
    let p_clamped = client.queue_peek(q_spill, None, 10, 10_000, false).unwrap();
    assert_eq!(
        p_clamped.entries[0].preview.len(),
        MAX_QUEUE_PEEK_PREVIEW_BYTES as usize
    );
    assert_eq!(
        p_clamped.entries[0].preview,
        &body0[..MAX_QUEUE_PEEK_PREVIEW_BYTES as usize]
    );
    assert_eq!(
        p_clamped.entries[1].preview,
        &body1[..MAX_QUEUE_PEEK_PREVIEW_BYTES as usize]
    );
    assert_eq!(
        store.get_calls.load(Ordering::Relaxed),
        0,
        "QueuePeek must never call BlobStore::get"
    );
    assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 2);
    assert_eq!(
        store.get_range_bytes.load(Ordering::Relaxed),
        2 * (MAX_QUEUE_PEEK_PREVIEW_BYTES as usize)
    );

    // 3. Real 16 MiB wire frame cap: 5 in-flight messages each with a 4 MiB consumer_id (> 16 MiB
    //    combined) must stop early with done=false and finish cleanly on the next page.
    let q_frame = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "peek-frame",
            "q",
        ))
        .unwrap()
        .object_id;
    let big_cid = "x".repeat(4 * 1024 * 1024);
    for i in 0..5u32 {
        client
            .queue_put_batch(q_frame, &[format!("f{i}")], false)
            .unwrap();
        let d = client
            .queue_get(q_frame, &big_cid, 1, 0, 60_000, false)
            .unwrap();
        assert_eq!(d.len(), 1);
    }
    let fp1 = client.queue_peek(q_frame, None, 200, 64, false).unwrap();
    assert!(
        !fp1.done,
        "exceeding 16 MiB frame limit must stop early with done=false"
    );
    assert_eq!(
        fp1.entries.len(),
        3,
        "3 * 4 MiB fits in 16 MiB, 4 * 4 MiB + overhead exceeds it"
    );
    let fp2 = client
        .queue_peek(
            q_frame,
            Some(fp1.entries.last().unwrap().seq),
            200,
            64,
            false,
        )
        .unwrap();
    assert!(fp2.done);
    assert_eq!(fp2.entries.len(), 2);
    let all_seqs: Vec<u64> = fp1
        .entries
        .iter()
        .chain(fp2.entries.iter())
        .map(|e| e.seq)
        .collect();
    assert_eq!(all_seqs, vec![0, 1, 2, 3, 4]);
}

#[test]
fn page_reads_may_be_slow_and_are_not_run_inline() {
    let svc = DataService::in_memory();
    let payload = 1u64.to_le_bytes();
    assert!(svc.may_block_or_slow_op(Opcode::QueuePeek, 0, &payload));
    assert!(svc.may_block_or_slow_op(Opcode::DictScan, 0, &payload));
    assert!(!svc.may_block_or_slow_op(Opcode::QueueStats, 0, &payload));
    assert!(!svc.may_block_or_slow_op(Opcode::DictLen, 0, &payload));
}

#[test]
fn durable_write_timers_count_only_when_asked_for() {
    for timed in [false, true] {
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig {
                    time_durable_writes: timed,
                    ..DataServiceConfig::default()
                },
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let (server, mut client) = serve_and_connect(Arc::clone(&svc));
        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q");
        req.durable_default = true;
        let queue = client.create_or_open(&req).unwrap().object_id;
        client.queue_put_batch(queue, &[b"a"], true).unwrap();
        let t = svc.durable_timing();
        assert_eq!((t.gate_waits > 0, t.commits > 0), (timed, timed), "{t:?}");
        server.shutdown();
    }
}

#[test]
fn queue_get_max_bytes_packs_fitting_prefix_and_leaves_oversized_head_intact() {
    let svc = Arc::new(DataService::in_memory());
    let (server, mut client) = serve_and_connect(svc);

    let cases = [
        ("nondurable-auto", false, true, false),
        ("durable-auto", true, true, false),
        ("durable-sr", true, false, true),
        ("claim-lease", false, false, false),
    ];

    for (name, durable, auto_ack, single_reader) in cases {
        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "max-bytes", name);
        req.durable_default = durable;
        if single_reader {
            req.obj_flags = OBJ_FLAG_SINGLE_READER;
        }
        let qid = client.create_or_open(&req).unwrap().object_id;

        // Invalid tiny budgets (1..=3 cannot fit the 4-byte count header).
        for tiny in [1u32, 2, 3] {
            let err = client
                .queue_get_with_budget(qid, "c1", 10, 0, 0, auto_ack, durable, Some(tiny))
                .unwrap_err();
            assert_eq!(
                err.status_code(),
                StatusCode::InvalidFrame,
                "{name} tiny={tiny}"
            );
        }

        // 5 items x 100 bytes => 24 + 100 = 124 bytes each.
        // Budget 400 fits 4 + 3 * 124 = 376 bytes (3 items), not 4 (500 bytes).
        let items: Vec<Vec<u8>> = (0u8..5).map(|i| vec![i; 100]).collect();
        let slices: Vec<&[u8]> = items.iter().map(|v| v.as_slice()).collect();
        client.queue_put_batch(qid, &slices, durable).unwrap();

        let batch1 = client
            .queue_get_with_budget(qid, "c1", 10, 0, 30_000, auto_ack, durable, Some(400))
            .unwrap();
        assert_eq!(batch1.len(), 3, "{name}: should pack 3 fitting items");
        assert_eq!(batch1[0].payload, items[0]);
        assert_eq!(batch1[1].payload, items[1]);
        assert_eq!(batch1[2].payload, items[2]);

        let batch2 = client
            .queue_get_with_budget(qid, "c1", 10, 0, 30_000, auto_ack, durable, Some(400))
            .unwrap();
        assert_eq!(batch2.len(), 2, "{name}: remaining 2 items in order");
        assert_eq!(batch2[0].payload, items[3]);
        assert_eq!(batch2[1].payload, items[4]);

        if !auto_ack && !single_reader {
            let dids: Vec<u64> = batch1
                .iter()
                .chain(batch2.iter())
                .map(|d| d.delivery_id)
                .collect();
            assert_eq!(client.queue_ack(qid, &dids, durable).unwrap(), 5);
        }
        let acked_before = client.queue_stats(qid).unwrap().total_acked;
        assert_eq!(acked_before, 5, "{name}");

        // Head item = 1000 bytes (wire size = 4 + 24 + 1000 = 1028), followed by 50 bytes.
        let big = vec![0xABu8; 1000];
        let small = vec![0xCDu8; 50];
        client
            .queue_put_batch(qid, &[big.as_slice(), small.as_slice()], durable)
            .unwrap();

        // Refused immediately even when wait_ms > 0; item stays intact.
        let t0 = std::time::Instant::now();
        let err = client
            .queue_get_with_budget(qid, "c1", 10, 5_000, 30_000, auto_ack, durable, Some(400))
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::InvalidFrame, "{name}");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "{name}: oversized head must refuse immediately without waiting"
        );

        // Exact off-by-one boundary (1027 < 1028) also refuses without consuming.
        let err = client
            .queue_get_with_budget(qid, "c1", 10, 0, 30_000, auto_ack, durable, Some(1027))
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::InvalidFrame, "{name}");

        let st = client.queue_stats(qid).unwrap();
        assert_eq!(st.queued, 2, "{name}: oversized head must remain queued");
        assert_eq!(
            st.in_flight, 0,
            "{name}: oversized head must not be claimed"
        );
        assert_eq!(
            st.total_acked, acked_before,
            "{name}: refused get must not ack"
        );

        // Exact fitting boundary (1028) delivers only the big item with attempts == 1.
        let got_big = client
            .queue_get_with_budget(qid, "c2", 10, 0, 30_000, auto_ack, durable, Some(1028))
            .unwrap();
        assert_eq!(got_big.len(), 1, "{name}");
        assert_eq!(got_big[0].payload, big);
        assert_eq!(
            got_big[0].attempts, 1,
            "{name}: earlier refusals must not bump attempts"
        );

        // Omitted max_bytes (None) delivers the trailing small item.
        let got_small = client
            .queue_get_with_budget(qid, "c2", 10, 0, 30_000, auto_ack, durable, None)
            .unwrap();
        assert_eq!(got_small.len(), 1, "{name}");
        assert_eq!(got_small[0].payload, small);
    }

    server.shutdown();
}

#[test]
fn queue_get_max_bytes_spilled_and_waiting_refuses_without_consuming() {
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                blob_spill_threshold: 64,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let (server, mut client) = serve_and_connect(svc);

    for (name, durable, auto_ack) in [
        ("spilled-durable-auto", true, true),
        ("spilled-claim", false, false),
    ] {
        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "spilled-budget", name);
        req.durable_default = durable;
        let qid = client.create_or_open(&req).unwrap().object_id;

        // 4 spilled items x 200 bytes => 24 + 200 = 224 bytes each.
        // Budget 500 fits 4 + 2 * 224 = 452 bytes (2 items), not 3 (676 bytes).
        let items: Vec<Vec<u8>> = (0u8..4).map(|i| vec![i + 1; 200]).collect();
        let slices: Vec<&[u8]> = items.iter().map(|v| v.as_slice()).collect();
        client.queue_put_batch(qid, &slices, durable).unwrap();

        let b1 = client
            .queue_get_with_budget(qid, "c1", 10, 0, 30_000, auto_ack, durable, Some(500))
            .unwrap();
        assert_eq!(b1.len(), 2, "{name}");
        assert_eq!(b1[0].payload, items[0]);
        assert_eq!(b1[1].payload, items[1]);

        // Oversized head (200 bytes -> 228 wire bytes) refused under budget 200.
        let err = client
            .queue_get_with_budget(qid, "c1", 10, 0, 30_000, auto_ack, durable, Some(200))
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::InvalidFrame, "{name}");

        // Larger budget (explicit 0 = default) drains the remaining 2 items intact.
        let b2 = client
            .queue_get_with_budget(qid, "c2", 10, 0, 30_000, auto_ack, durable, Some(0))
            .unwrap();
        assert_eq!(b2.len(), 2, "{name}");
        assert_eq!(b2[0].payload, items[2]);
        assert_eq!(b2[1].payload, items[3]);
        assert_eq!(b2[0].attempts, 1, "{name}");

        // Waiting get on empty queue: producer puts an oversized spilled item while waiter waits.
        let addr = server.bound_addr().to_owned();
        let waiter = std::thread::spawn(move || {
            let mut wc = DataClient::connect(&addr).unwrap();
            wc.queue_get_with_budget(
                qid,
                "waiter",
                10,
                5_000,
                30_000,
                auto_ack,
                durable,
                Some(200),
            )
        });
        std::thread::sleep(Duration::from_millis(50));
        let big = vec![0xEEu8; 500];
        client
            .queue_put_batch(qid, &[big.as_slice()], durable)
            .unwrap();

        let err = waiter.join().unwrap().unwrap_err();
        assert_eq!(
            err.status_code(),
            StatusCode::InvalidFrame,
            "{name}: waiting oversized"
        );
        let st = client.queue_stats(qid).unwrap();
        assert_eq!(st.queued, 1, "{name}: waiting oversized must remain queued");

        let recovered = client
            .queue_get_with_budget(qid, "big-reader", 10, 0, 30_000, auto_ack, durable, None)
            .unwrap();
        assert_eq!(recovered.len(), 1, "{name}");
        assert_eq!(recovered[0].payload, big);
        assert_eq!(recovered[0].attempts, 1, "{name}");
    }

    server.shutdown();
}
