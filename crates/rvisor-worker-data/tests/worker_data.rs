#![forbid(unsafe_code)]

//! Comprehensive tests for `rvisor-worker-data`:
//! - Direct shared-memory single-reader Queue (`LocalShmQueue*`, unbatched, batched, multi-producer,
//!   adaptive spin + `eventfd` sleep)
//! - Competing multi-reader Queue (`LocalMultiReaderQueue`, claims, visibility timeouts, ack/nack)
//! - Same-worker bounded append log (`LocalRing`, retention, per-reader cursors, `RingLagged`)
//! - `WorkerDataDaemon` <-> `WardenDataClient` IPC over Unix socket + `SCM_RIGHTS` + `RingPair`
//!   (both in-process threads and real cross-process `rvisor-worker-data` child binary)
//! - `SO_PEERCRED` enforcement, optional `UpstreamDataRelay`, CLI `run_data_relay_main`, and clean
//!   RAII shutdown.

#[allow(dead_code, unused_imports)]
#[path = "../../rvisor-warden-data/src/lib.rs"]
mod warden_data;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_ring::{PeerCred, RingConfig, RingError, RingPair};
use rvisor_worker_data::{
    LocalMultiReaderQueue, LocalRing, SeekTarget, UpstreamDataRelay, WorkerDataConfig,
    WorkerDataDaemon, WorkerDataError, create_local_shm_queue, default_data_ring_pair_config,
    default_shm_queue_ring_config, run_data_relay_main,
};

use warden_data::{
    DataSessionSnapshot, FencingToken, HeldLeaseRecord, LeaseGuardian, LeaseKind, RestoreMode,
    SeekTarget as WardenSeekTarget, WardenDataClient, WardenDataError,
};

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-worker-data-{label}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII child-process guard ensuring spawned daemon binaries are ALWAYS terminated and reaped even
/// if a test panics (repo test isolation rule).
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn close_stdin_and_wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.child.as_mut().expect("child still running");
        drop(child.stdin.take());
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.child = None;
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let status = child.wait().expect("wait killed child");
                self.child = None;
                panic!("child process did not exit within {timeout:?} (status={status})");
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ===========================================================================
// 1. Direct Shared-Memory Single-Reader Queue (`shm_queue`)
// ===========================================================================

#[test]
fn shm_queue_single_and_batched_interleaved_fifo() {
    let cfg = RingConfig::new(64 * 1024, 4096).unwrap();
    let (mut prod, mut cons) = create_local_shm_queue(cfg).unwrap();

    // Single push including empty payload.
    prod.try_push(b"").unwrap();
    prod.try_push(b"alpha").unwrap();

    // Packed batch push.
    let batch = [b"b0".as_slice(), b"b1", b"b2", b"b3"];
    let packed = prod.try_push_batch(&batch).unwrap();
    assert_eq!(packed, 4);

    // Another single push right after batch.
    prod.try_push(b"omega").unwrap();

    // Consume all 7 messages one by one, verifying exact FIFO order.
    let mut out = Vec::new();
    let expected: &[&[u8]] = &[b"", b"alpha", b"b0", b"b1", b"b2", b"b3", b"omega"];
    for exp in expected {
        let n = cons.try_pop(&mut out).unwrap();
        assert_eq!(n, exp.len());
        assert_eq!(out.as_slice(), *exp);
    }
    assert!(matches!(
        cons.try_pop(&mut out),
        Err(WorkerDataError::Ring(RingError::Empty))
    ));
}

#[test]
fn shm_queue_batch_auto_chunks_over_max_msg_len_and_drains_zero_alloc() {
    // Small max_msg_len (256 B) forces 50 x 32 B messages to split cleanly across multiple frames.
    let cfg = RingConfig::new(16 * 1024, 256).unwrap();
    let (mut prod, mut cons) = create_local_shm_queue(cfg).unwrap();

    let messages: Vec<Vec<u8>> = (0..50u32)
        .map(|i| {
            let mut m = vec![(i & 0xFF) as u8; 32];
            m[0..4].copy_from_slice(&i.to_le_bytes());
            m
        })
        .collect();

    let sender = thread::spawn(move || prod.push_batch_blocking(&messages, None).unwrap());

    let mut received = Vec::with_capacity(50);
    while received.len() < 50 {
        let count = cons
            .drain_frame_blocking(Some(Duration::from_secs(2)), |slice| {
                received.push(slice.to_vec());
            })
            .unwrap();
        assert!(count >= 1);
    }
    let frames = sender.join().unwrap();
    assert!(
        frames > 1,
        "expected batch to span multiple frames, got {frames}"
    );
    assert_eq!(received.len(), 50);
    for (i, msg) in received.iter().enumerate() {
        assert_eq!(msg.len(), 32);
        assert_eq!(u32::from_le_bytes(msg[0..4].try_into().unwrap()), i as u32);
    }
}

#[test]
fn shm_queue_multi_producer_concurrent_integrity() {
    let cfg = default_shm_queue_ring_config();
    let (prod, mut cons) = create_local_shm_queue(cfg).unwrap();
    let mp = prod.into_multi_producer();

    const THREADS: usize = 4;
    const PER_THREAD: usize = 1_000;
    const TOTAL: usize = THREADS * PER_THREAD;

    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let mut p = mp.clone();
        handles.push(thread::spawn(move || {
            let mut batch = Vec::with_capacity(16);
            for i in 0..PER_THREAD {
                let mut msg = [0u8; 16];
                msg[0..8].copy_from_slice(&(tid as u64).to_le_bytes());
                msg[8..16].copy_from_slice(&(i as u64).to_le_bytes());
                batch.push(msg);
                if batch.len() == 16 {
                    p.push_batch_blocking(&batch, Some(Duration::from_secs(5)))
                        .unwrap();
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                p.push_batch_blocking(&batch, Some(Duration::from_secs(5)))
                    .unwrap();
            }
        }));
    }
    drop(mp);

    let mut per_thread_counts = [0usize; THREADS];
    let mut total_seen = 0usize;
    while total_seen < TOTAL {
        cons.drain_frame_blocking(Some(Duration::from_secs(5)), |slice| {
            assert_eq!(slice.len(), 16);
            let tid = u64::from_le_bytes(slice[0..8].try_into().unwrap()) as usize;
            per_thread_counts[tid] += 1;
            total_seen += 1;
        })
        .unwrap();
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(per_thread_counts, [PER_THREAD; THREADS]);
}

#[test]
fn shm_queue_eventfd_sleep_wake_and_close_drains_remaining() {
    // spin_iters = 0 forces kernel eventfd sleep/wake immediately!
    let cfg = RingConfig::new(8192, 1024).unwrap().with_spin_iters(0);
    let (mut prod, mut cons) = create_local_shm_queue(cfg).unwrap();

    let sender = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        prod.push_blocking(b"wake-1", Some(Duration::from_secs(2)))
            .unwrap();
        prod.push_batch_blocking(&[b"wake-2".as_slice(), b"wake-3"], None)
            .unwrap();
        prod.close();
    });

    let mut out = Vec::new();
    cons.pop_blocking(&mut out, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(out, b"wake-1");
    cons.pop_blocking(&mut out, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(out, b"wake-2");
    cons.pop_blocking(&mut out, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(out, b"wake-3");
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::from_secs(2))),
        Err(WorkerDataError::Closed)
    ));
    sender.join().unwrap();
}

#[test]
fn shm_queue_rejects_oversized_payload() {
    let cfg = RingConfig::new(4096, 64).unwrap();
    let (mut prod, _cons) = create_local_shm_queue(cfg).unwrap();
    // 64-byte payload + 1-byte tag = 65 > max_msg_len (64).
    let too_big = vec![0xAAu8; 64];
    assert!(matches!(
        prod.try_push(&too_big),
        Err(WorkerDataError::MessageTooLarge { len: 65, max: 64 })
    ));
    // 63-byte payload + 1-byte tag = 64 <= 64 succeeds!
    let fits = vec![0xBBu8; 63];
    prod.try_push(&fits).unwrap();
}

// ===========================================================================
// 2. Competing Multi-Reader Queue (`LocalMultiReaderQueue`)
// ===========================================================================

#[test]
fn multi_reader_queue_claims_ack_nack_and_visibility_expiry() {
    let q = LocalMultiReaderQueue::new(4, Duration::from_secs(5)).unwrap();
    let t0 = Instant::now();

    assert_eq!(q.put(b"m0".to_vec()).unwrap(), 0);
    assert_eq!(q.put(b"m1".to_vec()).unwrap(), 1);
    assert_eq!(q.put(b"m2".to_vec()).unwrap(), 2);
    assert_eq!(q.put(b"m3".to_vec()).unwrap(), 3);
    assert!(matches!(
        q.put(b"m4".to_vec()),
        Err(WorkerDataError::QueueFull)
    ));

    // Two competing consumers claim disjoint items.
    let c1 = q.get_at(101, 2, Some(Duration::from_millis(500)), t0);
    let c2 = q.get_at(202, 2, Some(Duration::from_millis(500)), t0);
    assert_eq!(c1.len(), 2);
    assert_eq!(c2.len(), 2);
    assert_eq!(c1[0].payload, b"m0");
    assert_eq!(c1[1].payload, b"m1");
    assert_eq!(c2[0].payload, b"m2");
    assert_eq!(c2[1].payload, b"m3");
    assert_eq!(q.ready_len(), 0);
    assert_eq!(q.in_flight_len(), 4);

    // Consumer 1 acks m0 and nacks m1.
    q.ack_at(c1[0].delivery_id, t0).unwrap();
    assert!(matches!(
        q.ack_at(c1[0].delivery_id, t0),
        Err(WorkerDataError::DeliveryNotFound(_))
    ));
    q.nack_at(c1[1].delivery_id, t0).unwrap();
    assert_eq!(q.ready_len(), 1);
    assert_eq!(q.in_flight_len(), 2);

    // Consumer 3 immediately picks up nacked m1 with attempts == 2!
    let c3 = q.get_at(
        303,
        1,
        Some(Duration::from_secs(10)),
        t0 + Duration::from_millis(10),
    );
    assert_eq!(c3.len(), 1);
    assert_eq!(c3[0].payload, b"m1");
    assert_eq!(c3[0].attempts, 2);
    q.ack_at(c3[0].delivery_id, t0 + Duration::from_millis(20))
        .unwrap();

    // Advance past consumer 2's 500ms visibility timeout: m2 and m3 expire & become reclaimable!
    let t_expired = t0 + Duration::from_millis(600);
    // Stale ack from consumer 2 MUST fail!
    assert!(matches!(
        q.ack_at(c2[0].delivery_id, t_expired),
        Err(WorkerDataError::DeliveryNotFound(_))
    ));
    let reclaimed = q.get_at(404, 10, Some(Duration::from_secs(5)), t_expired);
    assert_eq!(reclaimed.len(), 2);
    assert!(reclaimed.iter().all(|d| d.attempts == 2));
    let acked = q.ack_batch(&[reclaimed[0].delivery_id, reclaimed[1].delivery_id]);
    assert_eq!(acked, 2);
    assert_eq!(q.depth(), 0);
}

#[test]
fn multi_reader_queue_capped_get_never_leaks_inflight_lease() {
    let q = LocalMultiReaderQueue::new(4, Duration::from_secs(10)).unwrap();
    q.put(vec![0xAB; 512]).unwrap();
    let res = q.get_capped_at(1, 1, 128, None, Instant::now());
    assert!(matches!(res, Err(WorkerDataError::MessageTooLarge { .. })));
    assert_eq!(q.ready_len(), 1);
    assert_eq!(q.in_flight_len(), 0);
}

// ===========================================================================
// 3. Same-Worker Bounded Append Log (`LocalRing`)
// ===========================================================================

#[test]
fn local_ring_retention_cursors_lag_and_seek() {
    let ring = LocalRing::new(4).unwrap();
    assert_eq!(ring.earliest_seq(), 0);
    assert_eq!(ring.tail_seq(), 0);

    let (first, last, tail) =
        ring.append_batch_slices([b"e0".as_slice(), b"e1", b"e2"].into_iter());
    assert_eq!((first, last, tail), (0, 2, 3));

    // Reader 1 catches up to 3; reader 2 reads only 1 item (cursor = 1).
    let f1 = ring.fetch(1, 0, 0).unwrap();
    assert_eq!((f1.start_seq, f1.next_seq, f1.tail_seq), (0, 3, 3));
    assert_eq!(f1.items.len(), 3);
    assert_eq!(ring.fetch(1, 0, 0).unwrap().items.len(), 0);

    let f2 = ring.fetch(2, 1, 0).unwrap();
    assert_eq!((f2.start_seq, f2.next_seq), (0, 1));
    assert_eq!(f2.items[0].payload, b"e0");

    // Append 5 more entries: total 8 appended, capacity 4 => retained [4..8).
    let (first2, last2, tail2) =
        ring.append_batch_slices([b"e3".as_slice(), b"e4", b"e5", b"e6", b"e7"].into_iter());
    assert_eq!((first2, last2, tail2), (3, 7, 8));
    assert_eq!(ring.earliest_seq(), 4);
    assert_eq!(ring.tail_seq(), 8);

    // Reader 1 (at 3 < 4) and Reader 2 (at 1 < 4) BOTH get RingLagged!
    assert!(matches!(
        ring.fetch(1, 0, 0),
        Err(WorkerDataError::RingLagged {
            requested_seq: 3,
            earliest_seq: 4,
            tail_seq: 8
        })
    ));
    assert!(matches!(
        ring.fetch(2, 0, 0),
        Err(WorkerDataError::RingLagged {
            requested_seq: 1,
            earliest_seq: 4,
            tail_seq: 8
        })
    ));

    // Seeking to lagged exact seq fails; seeking past tail fails; seeking Earliest recovers!
    assert!(matches!(
        ring.seek(1, SeekTarget::Exact(2)),
        Err(WorkerDataError::RingLagged {
            requested_seq: 2,
            earliest_seq: 4,
            tail_seq: 8
        })
    ));
    assert!(matches!(
        ring.seek(1, SeekTarget::Exact(9)),
        Err(WorkerDataError::InvalidRequest(_))
    ));
    assert_eq!(ring.seek(1, SeekTarget::Earliest).unwrap(), (4, 4, 8));
    let recovered = ring.fetch(1, 0, 0).unwrap();
    assert_eq!(recovered.items.len(), 4);
    assert_eq!(recovered.items[0].seq, 4);
    assert_eq!(recovered.items[0].payload, b"e4");
    assert_eq!(recovered.items[3].seq, 7);
    assert_eq!(recovered.items[3].payload, b"e7");

    // Reader 2 seeks to Tail and sees only subsequent appends.
    assert_eq!(ring.seek(2, SeekTarget::Tail).unwrap(), (8, 4, 8));
    assert!(ring.fetch(2, 0, 0).unwrap().items.is_empty());
    ring.append(b"e8");
    let tail_read = ring.fetch(2, 0, 0).unwrap();
    assert_eq!(tail_read.items.len(), 1);
    assert_eq!(tail_read.items[0].seq, 8);
    assert_eq!(tail_read.items[0].payload, b"e8");
}

// ===========================================================================
// 4. WorkerDataDaemon <-> WardenDataClient over Unix Socket + RingPair
// ===========================================================================

struct EchoUpstreamRelay;

impl UpstreamDataRelay for EchoUpstreamRelay {
    fn forward(
        &self,
        sandbox_id: u64,
        object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError> {
        let mut out = Vec::with_capacity(16 + payload.len());
        out.extend_from_slice(&sandbox_id.to_le_bytes());
        out.extend_from_slice(&object_id.to_le_bytes());
        out.extend_from_slice(payload);
        Ok(out)
    }
}

#[test]
fn daemon_unix_socket_ring_queue_and_upstream_relay() {
    let dir = TempTestDir::new("unix-ipc");
    let sock = dir.path().join("data.sock");

    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(Arc::new(EchoUpstreamRelay));
    let handle = daemon.start_unix(&sock).unwrap();

    let mut c1 = WardenDataClient::connect_unix(&sock, 1001).unwrap();
    let mut c2 = WardenDataClient::connect_unix(&sock, 1002).unwrap();
    assert_eq!(c1.negotiated_version(), 1);
    c1.ping().unwrap();
    c2.ping().unwrap();

    // Shared Ring across two warden sessions with zero network hops.
    let r_info = c1.ring_create_or_open("events", 8).unwrap();
    let r_info2 = c2.ring_create_or_open("events", 8).unwrap();
    assert_eq!(r_info.ring_id, r_info2.ring_id);

    let batch = [b"ev-0".as_slice(), b"ev-1", b"ev-2", b"ev-3"];
    let ack = c1.ring_append_batch(r_info.ring_id, &batch).unwrap();
    assert_eq!((ack.first_seq, ack.last_seq, ack.tail_seq), (0, 3, 4));

    // Fetch via zero-alloc slice callback on client 2.
    let mut seen = Vec::new();
    let meta = c2
        .ring_fetch_slices(r_info2.ring_id, 42, 0, 0, |seq, bytes| {
            seen.push((seq, bytes.to_vec()));
        })
        .unwrap();
    assert_eq!((meta.start_seq, meta.next_seq, meta.tail_seq), (0, 4, 4));
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0], (0, b"ev-0".to_vec()));
    assert_eq!(seen[3], (3, b"ev-3".to_vec()));

    // Overwrite beyond retention capacity (8) so reader 99 lags.
    let _ = c2.ring_fetch(r_info2.ring_id, 99, 1, 0).unwrap();
    let more: Vec<&[u8]> = (0..10).map(|_| b"overflow".as_slice()).collect();
    c1.ring_append_batch(r_info.ring_id, &more).unwrap();
    let lag = c2.ring_fetch(r_info2.ring_id, 99, 0, 0);
    assert!(matches!(
        lag,
        Err(WardenDataError::RingLagged {
            requested_seq: 1,
            earliest_seq: 6,
            tail_seq: 14
        })
    ));
    let seeked = c2
        .ring_seek(r_info2.ring_id, 99, WardenSeekTarget::Earliest)
        .unwrap();
    assert_eq!(seeked.cursor, 6);
    assert_eq!(
        c2.ring_fetch(r_info2.ring_id, 99, 0, 0)
            .unwrap()
            .items
            .len(),
        8
    );

    // Competing multi-reader Queue over RingPair.
    let q1 = c1
        .queue_create_or_open("tasks", 32, Duration::from_secs(5))
        .unwrap();
    let q2 = c2
        .queue_create_or_open("tasks", 32, Duration::from_secs(5))
        .unwrap();
    assert_eq!(q1.queue_id, q2.queue_id);

    let put = c1
        .queue_put_batch(q1.queue_id, &[b"t0".as_slice(), b"t1", b"t2"])
        .unwrap();
    assert_eq!((put.first_seq, put.count, put.depth), (0, 3, 3));

    let d1 = c1
        .queue_get(q1.queue_id, 1, 2, Duration::from_secs(5))
        .unwrap();
    let d2 = c2
        .queue_get(q2.queue_id, 2, 2, Duration::from_secs(5))
        .unwrap();
    assert_eq!(d1.len(), 2);
    assert_eq!(d2.len(), 1);
    assert_eq!(d2[0].payload, b"t2");

    // Snapshot & clone hygiene verified end-to-end against live WardenDataClient!
    let parent_guardian = LeaseGuardian::new();
    let now = Instant::now();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            77,
            "db/primary",
            LeaseKind::Lock,
            FencingToken(9),
            now + Duration::from_secs(30),
            1_800_000_000_000,
            Duration::from_millis(500),
        ))
        .unwrap();
    let snap = DataSessionSnapshot::capture_from_session(&c1, &parent_guardian);
    assert_eq!(snap.in_flight_claims.len(), 2);
    assert_eq!(snap.held_leases.len(), 1);

    let encoded = snap.encode().unwrap();
    let decoded = DataSessionSnapshot::decode(&encoded).unwrap();
    let clone_guardian = LeaseGuardian::new();
    let restored = decoded.restore_clone(9999, &clone_guardian);
    assert_eq!(restored.mode, RestoreMode::Clone);
    assert_eq!(clone_guardian.active_lease_count(), 0);
    assert!(restored.in_flight_claims.is_empty());

    // Nack d1[1] so c2 picks it up, ack the rest.
    assert_eq!(c1.queue_ack(q1.queue_id, &[d1[0].delivery_id]).unwrap(), 1);
    assert_eq!(c1.queue_nack(q1.queue_id, &[d1[1].delivery_id]).unwrap(), 1);
    let d2_retry = c2
        .queue_get(q2.queue_id, 2, 1, Duration::from_secs(5))
        .unwrap();
    assert_eq!(d2_retry.len(), 1);
    assert_eq!(d2_retry[0].payload, b"t1");
    assert_eq!(d2_retry[0].attempts, 2);
    assert_eq!(
        c2.queue_ack(q2.queue_id, &[d2[0].delivery_id, d2_retry[0].delivery_id])
            .unwrap(),
        2
    );

    // Upstream relay hook forwards payload with sandbox_id + object_id.
    let reply = c1.upstream_relay(555, b"hello-upstream").unwrap();
    assert_eq!(u64::from_le_bytes(reply[0..8].try_into().unwrap()), 1001);
    assert_eq!(u64::from_le_bytes(reply[8..16].try_into().unwrap()), 555);
    assert_eq!(&reply[16..], b"hello-upstream");

    // Clean shutdown even while clients remain open.
    let stats = handle.stats();
    assert!(stats.accepted_sessions >= 2);
    assert!(stats.requests_handled >= 12);
    drop(handle);
    assert!(!sock.exists(), "socket file should be removed on Drop");
    c1.close();
    c2.close();
}

#[test]
fn daemon_enforces_so_peercred_validator() {
    let dir = TempTestDir::new("peercred");
    let sock = dir.path().join("auth.sock");

    let cfg = WorkerDataConfig {
        peer_cred_validator: Some(Arc::new(|_cred: PeerCred| {
            Err("rejected by test policy".into())
        })),
        ..WorkerDataConfig::default()
    };
    let daemon = WorkerDataDaemon::new(cfg).unwrap();
    let _handle = daemon.start_unix(&sock).unwrap();

    // Connecting peer should fail during RingPair attach because daemon rejects SO_PEERCRED.
    let err = WardenDataClient::connect_unix(&sock, 1).unwrap_err();
    assert!(
        matches!(
            err,
            WardenDataError::Ring(_) | WardenDataError::Io(_) | WardenDataError::Closed
        ),
        "unexpected error on rejected SO_PEERCRED: {err:?}"
    );
}

#[test]
fn daemon_in_process_ringpair_attach_and_drop() {
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_in_process();
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();

    let mut client = WardenDataClient::connect_endpoint(client_ep, 42).unwrap();
    client.ping().unwrap();
    let r = client.ring_create_or_open("inproc", 16).unwrap();
    client.ring_append(r.ring_id, b"hi").unwrap();
    let batch = client.ring_fetch(r.ring_id, 1, 0, 0).unwrap();
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].payload, b"hi");
}

// ===========================================================================
// 5. Real Cross-Process IPC (spawning `rvisor-worker-data` binary!)
// ===========================================================================

#[test]
fn cross_process_worker_data_daemon_over_scm_rights_ringpair() {
    let dir = TempTestDir::new("xproc");
    let sock = dir.path().join("relay.sock");
    let listen_arg = format!("unix://{}", sock.display());

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-data");
    let child = Command::new(bin)
        .args(["--listen", &listen_arg, "--spin-iters", "512"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-worker-data binary");
    let mut guard = ChildGuard::new(child);

    // Wait for child daemon to bind the Unix socket.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for rvisor-worker-data socket {}",
            sock.display()
        );
        thread::sleep(Duration::from_millis(5));
    }

    // Two clients from the parent process talk through the separate child daemon process!
    let mut producer_client = WardenDataClient::connect_unix(&sock, 501).unwrap();
    let mut consumer_client = WardenDataClient::connect_unix(&sock, 502).unwrap();

    let ring_p = producer_client
        .ring_create_or_open("xproc-ring", 256)
        .unwrap();
    let ring_c = consumer_client
        .ring_create_or_open("xproc-ring", 256)
        .unwrap();
    assert_eq!(ring_p.ring_id, ring_c.ring_id);

    let payloads: Vec<Vec<u8>> = (0..64u32)
        .map(|i| format!("cross-process-msg-{i:04}").into_bytes())
        .collect();
    let ack = producer_client
        .ring_append_batch(ring_p.ring_id, &payloads)
        .unwrap();
    assert_eq!((ack.first_seq, ack.last_seq, ack.tail_seq), (0, 63, 64));

    let fetched = consumer_client
        .ring_fetch(ring_c.ring_id, 77, 0, 0)
        .unwrap();
    assert_eq!(fetched.items.len(), 64);
    for (i, entry) in fetched.items.iter().enumerate() {
        assert_eq!(entry.seq, i as u64);
        assert_eq!(entry.payload, payloads[i]);
    }

    // Also exercise Queue across processes.
    let qp = producer_client
        .queue_create_or_open("xproc-queue", 64, Duration::from_secs(10))
        .unwrap();
    let qc = consumer_client
        .queue_create_or_open("xproc-queue", 64, Duration::from_secs(10))
        .unwrap();
    producer_client
        .queue_put_batch(qp.queue_id, &[b"job-a".as_slice(), b"job-b"])
        .unwrap();
    let got = consumer_client
        .queue_get(qc.queue_id, 1, 2, Duration::from_secs(10))
        .unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].payload, b"job-a");
    assert_eq!(got[1].payload, b"job-b");
    assert_eq!(
        consumer_client
            .queue_ack(qc.queue_id, &[got[0].delivery_id, got[1].delivery_id])
            .unwrap(),
        2
    );

    producer_client.close();
    consumer_client.close();

    // Closing child stdin triggers clean shutdown (standard worker supervisor lifecycle).
    let status = guard.close_stdin_and_wait(Duration::from_secs(5));
    assert!(
        status.success(),
        "rvisor-worker-data exited abnormally: {status}"
    );
    assert!(
        !sock.exists(),
        "daemon should unlink socket on clean shutdown"
    );
}

#[test]
fn cli_run_data_relay_main_help_version_and_exit_after() {
    run_data_relay_main(&["--help".into()]).unwrap();
    run_data_relay_main(&["--version".into()]).unwrap();

    let dir = TempTestDir::new("cli");
    let sock = dir.path().join("cli.sock");
    run_data_relay_main(&[
        "--listen".into(),
        format!("unix://{}", sock.display()),
        "--exit-after-ms".into(),
        "30".into(),
    ])
    .unwrap();
    assert!(!sock.exists());

    // Invalid scheme rejected cleanly.
    assert!(matches!(
        run_data_relay_main(&["--listen".into(), "tcp://127.0.0.1:0".into()]),
        Err(WorkerDataError::InvalidConfig(_))
    ));
}

#[test]
fn shm_queue_scm_rights_handover_attach() {
    use rvisor_ring::{recv_fds, send_fds};
    use rvisor_worker_data::{LocalShmQueueConsumer, LocalShmQueueProducer};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::net::UnixStream;

    let cfg = RingConfig::new(16 * 1024, 2048).unwrap();
    let (prod, cons) = create_local_shm_queue(cfg).unwrap();
    let (p_shm, p_rx, p_tx) = prod.try_clone_handover_fds().unwrap();
    let (c_shm, c_rx, c_tx) = cons.try_clone_handover_fds().unwrap();
    drop(prod);
    drop(cons);

    // Wait: dropping original prod/cons marks them closed, so attach BEFORE dropping!
    let _ = (p_shm, p_rx, p_tx, c_shm, c_rx, c_tx);

    let (mut prod2, cons2) = create_local_shm_queue(cfg).unwrap();
    let (c_shm2, c_rx2, c_tx2) = cons2.try_clone_handover_fds().unwrap();
    let (sa, sb) = UnixStream::pair().unwrap();
    let fds: [BorrowedFd<'_>; 3] = [c_shm2.as_fd(), c_rx2.as_fd(), c_tx2.as_fd()];
    send_fds(&sa, b"qfd", &fds).unwrap();

    let mut tag = [0u8; 8];
    let (n, mut recv) = recv_fds(&sb, &mut tag, 3).unwrap();
    assert_eq!(&tag[..n], b"qfd");
    let tx_fd = recv.pop().unwrap();
    let rx_fd = recv.pop().unwrap();
    let shm_fd = recv.pop().unwrap();

    let mut attached_cons = LocalShmQueueConsumer::attach(shm_fd, rx_fd, tx_fd, 64).unwrap();
    let dummy_prod =
        LocalShmQueueProducer::from_producer(rvisor_ring::ShmRing::create_pair(cfg).unwrap().0);
    assert!(dummy_prod.max_payload_len() > 0);
    dummy_prod.close();

    prod2
        .push_batch_blocking(&[b"fd-msg-1".as_slice(), b"fd-msg-2"], None)
        .unwrap();
    let mut out = Vec::new();
    attached_cons
        .pop_blocking(&mut out, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(out, b"fd-msg-1");
    attached_cons
        .pop_blocking(&mut out, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(out, b"fd-msg-2");
    drop(cons2);
}

#[test]
fn end_to_end_resume_and_clone_ring_cursor_restoration() {
    let dir = TempTestDir::new("snap-e2e");
    let sock = dir.path().join("snap.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let _handle = daemon.start_unix(&sock).unwrap();

    let mut parent = WardenDataClient::connect_unix(&sock, 10).unwrap();
    let ring = parent.ring_create_or_open("checkpoints", 128).unwrap();
    let msgs: Vec<Vec<u8>> = (0..10u32)
        .map(|i| format!("seq-{i}").into_bytes())
        .collect();
    parent.ring_append_batch(ring.ring_id, &msgs).unwrap();

    // Parent reads first 4 entries (cursor advances to 4), claims 1 queue item, holds 1 lock.
    let first4 = parent.ring_fetch(ring.ring_id, 1, 4, 0).unwrap();
    assert_eq!(first4.next_seq, 4);
    let q = parent
        .queue_create_or_open("work", 16, Duration::from_secs(30))
        .unwrap();
    parent.queue_put(q.queue_id, b"exclusive-work").unwrap();
    let claimed = parent
        .queue_get(q.queue_id, 1, 1, Duration::from_secs(30))
        .unwrap();
    assert_eq!(claimed.len(), 1);

    let parent_guardian = LeaseGuardian::new();
    let now = Instant::now();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            50,
            "lock-a",
            LeaseKind::Lock,
            FencingToken(3),
            now + Duration::from_secs(30),
            1_800_000_030_000,
            Duration::from_millis(500),
        ))
        .unwrap();

    // Upstream relay not installed => clean error!
    assert!(matches!(
        parent.upstream_relay(1, b"x"),
        Err(WardenDataError::RemoteError { code: 8, .. })
    ));

    let snap_bytes = DataSessionSnapshot::capture_from_session(&parent, &parent_guardian)
        .encode()
        .unwrap();
    let decoded = DataSessionSnapshot::decode(&snap_bytes).unwrap();

    // Clone connects as a fresh sandbox: 0 leases, 0 queue claims, Ring cursor seeks to 4!
    let mut clone_client = WardenDataClient::connect_unix(&sock, 20).unwrap();
    let clone_guardian = LeaseGuardian::new();
    let restored = decoded.restore_clone(20, &clone_guardian);
    assert_eq!(clone_guardian.active_lease_count(), 0);
    assert!(restored.in_flight_claims.is_empty());
    restored.apply_to_client(&mut clone_client).unwrap();

    let clone_ring = clone_client.ring_create_or_open("checkpoints", 0).unwrap();
    let remaining = clone_client
        .ring_fetch(clone_ring.ring_id, 1, 0, 0)
        .unwrap();
    assert_eq!(remaining.start_seq, 4);
    assert_eq!(remaining.items.len(), 6);
    assert_eq!(remaining.items[0].payload, b"seq-4");
    assert_eq!(remaining.items[5].payload, b"seq-9");
}
