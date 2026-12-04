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

use rvisor_protocol::JobId;
use rvisor_ring::{PeerCred, RingConfig, RingError, RingPair};
use rvisor_worker_data::{
    LocalMultiReaderQueue, LocalRing, SeekTarget, UpstreamDataRelay, WORKER_DATA_PROTO_VERSION,
    WorkerDataConfig, WorkerDataDaemon, WorkerDataError, create_local_shm_queue,
    default_data_ring_pair_config, default_shm_queue_ring_config, run_data_relay_main,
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
            .drain_frame_blocking(Some(Duration::from_secs(30)), |slice| {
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
        prod.push_blocking(b"wake-1", Some(Duration::from_secs(30)))
            .unwrap();
        prod.push_batch_blocking(&[b"wake-2".as_slice(), b"wake-3"], None)
            .unwrap();
        prod.close();
    });

    let mut out = Vec::new();
    cons.pop_blocking(&mut out, Some(Duration::from_secs(30)))
        .unwrap();
    assert_eq!(out, b"wake-1");
    cons.pop_blocking(&mut out, Some(Duration::from_secs(30)))
        .unwrap();
    assert_eq!(out, b"wake-2");
    cons.pop_blocking(&mut out, Some(Duration::from_secs(30)))
        .unwrap();
    assert_eq!(out, b"wake-3");
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::from_secs(30))),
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
        job_id: JobId,
        object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError> {
        let mut out = Vec::with_capacity(JobId::WIRE_LEN + 8 + payload.len());
        out.extend_from_slice(&job_id.to_le_bytes());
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

    let mut c1 = WardenDataClient::connect_unix(&sock, JobId::new(0, 1001)).unwrap();
    let mut c2 = WardenDataClient::connect_unix(&sock, JobId::new(0, 1002)).unwrap();
    assert_eq!(c1.negotiated_version(), WORKER_DATA_PROTO_VERSION);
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
    let restored = decoded.restore_clone(JobId::new(0, 9999), &clone_guardian);
    assert_eq!(restored.mode, RestoreMode::Clone);
    assert_eq!(restored.job_id, JobId::new(0, 9999));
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

    // Upstream relay hook forwards payload with full JobId + object_id.
    let reply = c1.upstream_relay(555, b"hello-upstream").unwrap();
    assert_eq!(
        JobId::from_le_bytes(reply[0..JobId::WIRE_LEN].try_into().unwrap()),
        JobId::new(0, 1001)
    );
    assert_eq!(
        u64::from_le_bytes(
            reply[JobId::WIRE_LEN..JobId::WIRE_LEN + 8]
                .try_into()
                .unwrap()
        ),
        555
    );
    assert_eq!(&reply[JobId::WIRE_LEN + 8..], b"hello-upstream");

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
    let err = WardenDataClient::connect_unix(&sock, JobId::new(0, 1)).unwrap_err();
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

    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 42)).unwrap();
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
    let deadline = Instant::now() + Duration::from_secs(30);
    while !sock.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for rvisor-worker-data socket {}",
            sock.display()
        );
        thread::sleep(Duration::from_millis(5));
    }

    // Two clients from the parent process talk through the separate child daemon process!
    let mut producer_client = WardenDataClient::connect_unix(&sock, JobId::new(0, 501)).unwrap();
    let mut consumer_client = WardenDataClient::connect_unix(&sock, JobId::new(0, 502)).unwrap();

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
    let status = guard.close_stdin_and_wait(Duration::from_secs(30));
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

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-data");
    let expected_version = format!(
        "rvisor-worker-data {}\n",
        rvisor_protocol::BINARY_VERSION_TAG
    );
    for flag in ["-V", "--version"] {
        let out = Command::new(bin)
            .arg(flag)
            .output()
            .expect("run rvisor-worker-data --version");
        assert!(out.status.success(), "{flag} must exit 0");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected_version);
    }
    let help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run rvisor-worker-data --help");
    assert!(help.status.success(), "--help must exit 0");
    assert!(
        String::from_utf8_lossy(&help.stdout).starts_with(&format!(
            "rvisor-worker-data ({})",
            rvisor_protocol::BINARY_VERSION_TAG
        )),
        "unexpected --help header: {}",
        String::from_utf8_lossy(&help.stdout)
    );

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

    let mut parent = WardenDataClient::connect_unix(&sock, JobId::new(0, 10)).unwrap();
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

    // Upstream relay not installed => clean typed error!
    assert!(matches!(
        parent.upstream_relay(1, b"x"),
        Err(WardenDataError::UpstreamUnavailable(_))
    ));

    let snap_bytes = DataSessionSnapshot::capture_from_session(&parent, &parent_guardian)
        .encode()
        .unwrap();
    let decoded = DataSessionSnapshot::decode(&snap_bytes).unwrap();

    // Clone connects as a fresh sandbox: 0 leases, 0 queue claims, Ring cursor seeks to 4!
    let mut clone_client = WardenDataClient::connect_unix(&sock, JobId::new(0, 20)).unwrap();
    let clone_guardian = LeaseGuardian::new();
    let restored = decoded.restore_clone(JobId::new(0, 20), &clone_guardian);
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

// ===========================================================================
// 6. Security, DoS, Wire Hardening, & Adversarial Regression Tests
// ===========================================================================

#[test]
fn b1_local_ring_lazy_allocation_and_daemon_resource_caps() {
    // LocalRing must allocate circular slots lazily up to `capacity`, not upfront.
    let big_ring = LocalRing::new(1_000_000).unwrap();
    assert_eq!(big_ring.allocated_slots(), 0);
    big_ring.append(b"one");
    big_ring.append(b"two");
    big_ring.append(b"three");
    assert_eq!(big_ring.allocated_slots(), 3);

    // Daemon enforces max_ring_capacity, max_queue_capacity, max_rings, max_queues,
    // and max_readers_per_ring with `InvalidRequest` instead of OOM.
    let cfg = WorkerDataConfig {
        default_ring_capacity: 16,
        max_ring_capacity: 64,
        default_queue_capacity: 16,
        max_queue_capacity: 32,
        max_rings: 2,
        max_queues: 2,
        max_readers_per_ring: 2,
        ..WorkerDataConfig::default()
    };
    let daemon = WorkerDataDaemon::new(cfg).unwrap();
    let handle = daemon.start_in_process();
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 1)).unwrap();

    // Oversized ring / queue capacity rejected cleanly with InvalidRequest.
    assert!(matches!(
        client.ring_create_or_open("oom-ring", u32::MAX),
        Err(WardenDataError::InvalidRequest(_))
    ));
    assert!(matches!(
        client.queue_create_or_open("oom-queue", u32::MAX, Duration::from_secs(5)),
        Err(WardenDataError::InvalidRequest(_))
    ));

    // max_rings = 2 enforced; re-opening existing rings still succeeds.
    let r1 = client.ring_create_or_open("r1", 16).unwrap();
    let _r2 = client.ring_create_or_open("r2", 16).unwrap();
    assert_eq!(
        client.ring_create_or_open("r1", 0).unwrap().ring_id,
        r1.ring_id
    );
    assert!(matches!(
        client.ring_create_or_open("r3", 16),
        Err(WardenDataError::InvalidRequest(_))
    ));

    // max_queues = 2 enforced; re-opening existing queues still succeeds.
    let q1 = client
        .queue_create_or_open("q1", 16, Duration::from_secs(5))
        .unwrap();
    let _q2 = client
        .queue_create_or_open("q2", 16, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        client
            .queue_create_or_open("q1", 0, Duration::ZERO)
            .unwrap()
            .queue_id,
        q1.queue_id
    );
    assert!(matches!(
        client.queue_create_or_open("q3", 16, Duration::from_secs(5)),
        Err(WardenDataError::InvalidRequest(_))
    ));

    // max_readers_per_ring = 2 enforced on both fetch and seek.
    client.ring_append(r1.ring_id, b"msg").unwrap();
    let _ = client.ring_fetch(r1.ring_id, 1, 1, 0).unwrap();
    let _ = client.ring_fetch(r1.ring_id, 2, 1, 0).unwrap();
    assert!(matches!(
        client.ring_fetch(r1.ring_id, 3, 1, 0),
        Err(WardenDataError::InvalidRequest(_))
    ));
    assert!(matches!(
        client.ring_seek(r1.ring_id, 3, WardenSeekTarget::Earliest),
        Err(WardenDataError::InvalidRequest(_))
    ));
    // Existing readers remain usable.
    assert!(client.ring_fetch(r1.ring_id, 1, 1, 0).is_ok());

    client.close();
    handle.shutdown();
}

#[test]
fn b2_multi_reader_queue_expiries_cleanup_visibility_cap_and_fifo_requeue() {
    use rvisor_worker_data::MAX_VISIBILITY_TIMEOUT_MS;

    // Oversized default visibility timeout rejected on construction.
    assert!(matches!(
        LocalMultiReaderQueue::new(4, Duration::from_millis(MAX_VISIBILITY_TIMEOUT_MS + 1)),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    let q = LocalMultiReaderQueue::new(16, Duration::from_secs(60)).unwrap();
    let t0 = Instant::now();

    for i in 0..8u32 {
        q.put(format!("item-{i}").into_bytes()).unwrap();
    }

    // Claim 4 items: expiry index stays strictly 1:1 with in_flight.
    let batch = q.get_at(1, 4, Some(Duration::from_secs(60)), t0);
    assert_eq!(batch.len(), 4);
    assert_eq!(q.in_flight_len(), 4);
    assert_eq!(q.tracked_expiry_count(), 4);

    // Individual ack + batch ack + individual nack + batch nack remove expiries IMMEDIATELY!
    q.ack_at(batch[0].delivery_id, t0).unwrap();
    assert_eq!(q.in_flight_len(), 3);
    assert_eq!(q.tracked_expiry_count(), 3);

    assert_eq!(q.ack_batch(&[batch[1].delivery_id]), 1);
    assert_eq!(q.in_flight_len(), 2);
    assert_eq!(q.tracked_expiry_count(), 2);

    q.nack_at(batch[2].delivery_id, t0).unwrap();
    assert_eq!(q.in_flight_len(), 1);
    assert_eq!(q.tracked_expiry_count(), 1);

    assert_eq!(q.nack_batch(&[batch[3].delivery_id]), 1);
    assert_eq!(q.in_flight_len(), 0);
    assert_eq!(
        q.tracked_expiry_count(),
        0,
        "expiries set must be empty immediately after ack/nack with zero leaked entries"
    );

    // Instant overflow protection: get_capped_at rejects oversized visibility timeout without
    // claiming or immediately expiring the item; get_at clamps safely.
    assert!(matches!(
        q.get_capped_at(1, 1, 4096, Some(Duration::MAX), t0),
        Err(WorkerDataError::InvalidRequest(_))
    ));
    assert_eq!(q.in_flight_len(), 0);
    let clamped = q.get_at(1, 1, Some(Duration::MAX), t0);
    assert_eq!(clamped.len(), 1);
    // Clamped to MAX_VISIBILITY_TIMEOUT (24h), so it MUST NOT expire at t0 + 1s!
    assert_eq!(q.reclaim_expired_at(t0 + Duration::from_secs(1)), 0);
    assert_eq!(q.in_flight_len(), 1);
    q.ack_at(clamped[0].delivery_id, t0 + Duration::from_secs(1))
        .unwrap();
    assert_eq!(q.tracked_expiry_count(), 0);

    // Daemon wire RPC also rejects visibility_timeout_ms > MAX_VISIBILITY_TIMEOUT_MS.
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_in_process();
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 1)).unwrap();
    assert!(matches!(
        client.queue_create_or_open(
            "bad-vis",
            8,
            Duration::from_millis(MAX_VISIBILITY_TIMEOUT_MS + 1)
        ),
        Err(WardenDataError::InvalidRequest(_))
    ));
    let qh = client
        .queue_create_or_open("good-vis", 8, Duration::from_secs(5))
        .unwrap();
    client.queue_put(qh.queue_id, b"v").unwrap();
    assert!(matches!(
        client.queue_get(
            qh.queue_id,
            1,
            1,
            Duration::from_millis(MAX_VISIBILITY_TIMEOUT_MS + 1)
        ),
        Err(WardenDataError::InvalidRequest(_))
    ));
    client.close();
    handle.shutdown();

    // m1: FIFO order preserved across multi-item `nack_batch` and `reclaim_expired_at`.
    // `nack_batch` reclaims against the real clock, so the claims outlive any stall before it.
    let fq = LocalMultiReaderQueue::new(16, Duration::from_secs(60)).unwrap();
    fq.put_batch_slices([b"a".as_slice(), b"b", b"c", b"d"].into_iter())
        .unwrap();
    let t1 = Instant::now();
    let claimed = fq.get_at(1, 3, Some(Duration::from_secs(60)), t1);
    let ids: Vec<u64> = claimed.iter().map(|d| d.delivery_id).collect();
    assert_eq!(fq.nack_batch(&ids), 3);
    let after_nack = fq.get_at(2, 4, Some(Duration::from_secs(60)), t1);
    let payloads_nack: Vec<&[u8]> = after_nack.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(payloads_nack, vec![b"a", b"b", b"c", b"d"]);

    // Expire all 4 together at t1 + 120s => reclaimed in exact FIFO order [a, b, c, d].
    let t_exp = t1 + Duration::from_secs(120);
    assert_eq!(fq.reclaim_expired_at(t_exp), 4);
    assert_eq!(fq.tracked_expiry_count(), 0);
    let after_exp = fq.get_at(3, 4, Some(Duration::from_secs(5)), t_exp);
    let payloads_exp: Vec<&[u8]> = after_exp.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(payloads_exp, vec![b"a", b"b", b"c", b"d"]);
}

#[test]
fn b4_shm_queue_consumer_adversarial_torn_and_trailing_frames_never_wedge() {
    use rvisor_ring::ShmRing;
    use rvisor_worker_data::LocalShmQueueConsumer;

    let cfg = RingConfig::new(16 * 1024, 1024).unwrap();
    let (mut raw_prod, raw_cons) = ShmRing::create_pair(cfg).unwrap();
    let mut cons = LocalShmQueueConsumer::from_consumer(raw_cons);

    // Construct a torn batch frame: TAG_BATCH, count=2, item0="ok", item1 len=100 but only 2 bytes.
    let mut torn_batch = vec![0x01u8];
    torn_batch.extend_from_slice(&2u32.to_le_bytes());
    torn_batch.extend_from_slice(&2u32.to_le_bytes());
    torn_batch.extend_from_slice(b"ok");
    torn_batch.extend_from_slice(&100u32.to_le_bytes());
    torn_batch.extend_from_slice(b"ab");

    // Construct a batch frame with trailing garbage byte after all valid items.
    let mut trailing_batch = vec![0x01u8];
    trailing_batch.extend_from_slice(&2u32.to_le_bytes());
    trailing_batch.extend_from_slice(&2u32.to_le_bytes());
    trailing_batch.extend_from_slice(b"aa");
    trailing_batch.extend_from_slice(&2u32.to_le_bytes());
    trailing_batch.extend_from_slice(b"bb");
    trailing_batch.push(0xFF); // trailing garbage!

    let bad_frames: Vec<&[u8]> = vec![
        b"",                             // empty frame
        &[0x99, 1, 2],                   // unknown tag
        &[0x01, 0x02, 0x00],             // truncated batch header
        &[0x01, 0, 0, 0, 0],             // zero count
        &[0x01, 0x01, 0x00, 0x01, 0x00], // count = 65537 > MAX_BATCH_ITEMS
        &torn_batch,                     // torn item 2
        &trailing_batch,                 // trailing garbage
    ];

    // Path 1: `try_drain_frame` must reject every bad frame with 0 callback invocations,
    // leave `arm_wakeup` un-wedged, and deliver the valid frame pushed immediately after.
    for (idx, bad) in bad_frames.iter().enumerate() {
        raw_prod.try_push(bad).unwrap();
        let mut called = 0usize;
        let err = cons.try_drain_frame(|_| called += 1).unwrap_err();
        assert!(
            matches!(err, WorkerDataError::Protocol(_)),
            "bad frame #{idx} expected Protocol error, got {err:?}"
        );
        assert_eq!(called, 0, "bad frame #{idx} must not invoke on_msg");
        // Consumer must not believe buffered items remain!
        assert!(cons.arm_wakeup().unwrap());
        cons.disarm_wakeup().unwrap();

        // Next valid single frame must decode cleanly.
        let mut ok_frame = vec![0x00u8];
        ok_frame.extend_from_slice(b"healthy");
        raw_prod.try_push(&ok_frame).unwrap();
        let mut seen = Vec::new();
        assert_eq!(cons.try_drain_frame(|s| seen.push(s.to_vec())).unwrap(), 1);
        assert_eq!(seen, vec![b"healthy".to_vec()]);
    }

    // Path 2: `try_pop` must also reject torn and trailing frames without wedging.
    let mut out = Vec::new();
    for bad in [&torn_batch, &trailing_batch] {
        raw_prod.try_push(bad).unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(WorkerDataError::Protocol(_))
        ));
        assert!(cons.arm_wakeup().unwrap());
        cons.disarm_wakeup().unwrap();

        let mut ok_batch = vec![0x01u8];
        ok_batch.extend_from_slice(&2u32.to_le_bytes());
        ok_batch.extend_from_slice(&2u32.to_le_bytes());
        ok_batch.extend_from_slice(b"m1");
        ok_batch.extend_from_slice(&2u32.to_le_bytes());
        ok_batch.extend_from_slice(b"m2");
        raw_prod.try_push(&ok_batch).unwrap();
        cons.try_pop(&mut out).unwrap();
        assert_eq!(out, b"m1");
        // While item 2 is buffered locally, arm_wakeup returns Ok(false).
        assert!(!cons.arm_wakeup().unwrap());
        cons.try_pop(&mut out).unwrap();
        assert_eq!(out, b"m2");
        assert!(cons.arm_wakeup().unwrap());
        cons.disarm_wakeup().unwrap();
    }
}

#[test]
fn b5_ring_fetch_and_queue_get_capped_at_max_batch_items() {
    use rvisor_ring::RingPairConfig;
    use rvisor_worker_data::{
        MAX_BATCH_ITEMS, QueueDelivery, WORKER_DATA_PROTO_VERSION,
        proto::encode_queue_deliveries_into,
    };

    // Guard in `encode_queue_deliveries_into`.
    let too_many: Vec<QueueDelivery> = (0..=MAX_BATCH_ITEMS)
        .map(|i| QueueDelivery {
            delivery_id: i as u64 + 1,
            seq: i as u64,
            attempts: 1,
            payload: Vec::new(),
        })
        .collect();
    let mut buf = Vec::new();
    assert!(matches!(
        encode_queue_deliveries_into(&mut buf, WORKER_DATA_PROTO_VERSION, 1, &too_many),
        Err(WorkerDataError::Protocol(_))
    ));

    // Large RingPair frame (>= 2 MiB) so >65,536 empty entries would easily fit in one frame
    // if server failed to cap item count at MAX_BATCH_ITEMS.
    let ring_cfg = RingConfig::new(4 * 1024 * 1024, 2 * 1024 * 1024).unwrap();
    let cfg = WorkerDataConfig {
        ring_config: RingPairConfig::symmetric(ring_cfg),
        default_ring_capacity: 131_072,
        default_queue_capacity: 131_072,
        ..WorkerDataConfig::default()
    };
    let daemon = WorkerDataDaemon::new(cfg).unwrap();
    let handle = daemon.start_in_process();
    let (client_ep, server_ep) = RingPair::create(RingPairConfig::symmetric(ring_cfg)).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 7)).unwrap();

    let total = MAX_BATCH_ITEMS + 64;
    let ring = client
        .ring_create_or_open("huge-empty-ring", 131_072)
        .unwrap();
    let empty_chunk: Vec<&[u8]> = vec![b"".as_slice(); 1024];
    for _ in 0..(total / 1024) {
        client
            .ring_append_batch(ring.ring_id, &empty_chunk)
            .unwrap();
    }
    let rem = total % 1024;
    if rem > 0 {
        client
            .ring_append_batch(ring.ring_id, &empty_chunk[..rem])
            .unwrap();
    }

    // Requesting unlimited (`max_items = 0`) MUST cap at MAX_BATCH_ITEMS and decode cleanly.
    let first_meta = client
        .ring_fetch_slices(ring.ring_id, 1, 0, 0, |_, _| {})
        .unwrap();
    assert_eq!(first_meta.count, MAX_BATCH_ITEMS);
    assert_eq!(first_meta.next_seq, MAX_BATCH_ITEMS as u64);

    let second_meta = client
        .ring_fetch_slices(ring.ring_id, 1, 100_000, 0, |_, _| {})
        .unwrap();
    assert_eq!(second_meta.count, 64);
    assert_eq!(second_meta.next_seq, total as u64);

    // Queue with > MAX_BATCH_ITEMS empty entries: QueueGet with max_items=100_000 caps cleanly.
    let q = client
        .queue_create_or_open("huge-empty-queue", 131_072, Duration::from_secs(30))
        .unwrap();
    for _ in 0..(total / 1024) {
        client.queue_put_batch(q.queue_id, &empty_chunk).unwrap();
    }
    if rem > 0 {
        client
            .queue_put_batch(q.queue_id, &empty_chunk[..rem])
            .unwrap();
    }
    let got1 = client
        .queue_get(q.queue_id, 1, 100_000, Duration::from_secs(30))
        .unwrap();
    assert!(got1.len() <= MAX_BATCH_ITEMS);
    assert_eq!(got1.len(), MAX_BATCH_ITEMS);
    let got2 = client
        .queue_get(q.queue_id, 1, 100_000, Duration::from_secs(30))
        .unwrap();
    assert_eq!(got2.len(), 64);

    client.close();
    handle.shutdown();
}

#[test]
fn b6_daemon_multi_queue_delivery_id_isolation() {
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_in_process();
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 11)).unwrap();

    let qa = client
        .queue_create_or_open("alpha", 16, Duration::from_secs(30))
        .unwrap();
    let qb = client
        .queue_create_or_open("beta", 16, Duration::from_secs(30))
        .unwrap();
    client.queue_put(qa.queue_id, b"from-alpha").unwrap();
    client.queue_put(qb.queue_id, b"from-beta").unwrap();

    let da = client
        .queue_get(qa.queue_id, 1, 1, Duration::from_secs(30))
        .unwrap();
    let db = client
        .queue_get(qb.queue_id, 1, 1, Duration::from_secs(30))
        .unwrap();
    assert_eq!(da.len(), 1);
    assert_eq!(db.len(), 1);
    // Daemon issues globally unique delivery IDs across queues.
    assert_ne!(da[0].delivery_id, db[0].delivery_id);

    let claims = client.in_flight_claims_snapshot();
    assert_eq!(claims.len(), 2);
    assert_eq!(claims[0].queue_name, "alpha");
    assert_eq!(claims[1].queue_name, "beta");

    // Acking alpha preserves beta's claim cleanly.
    assert_eq!(
        client.queue_ack(qa.queue_id, &[da[0].delivery_id]).unwrap(),
        1
    );
    let remaining = client.in_flight_claims_snapshot();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].queue_name, "beta");
    assert_eq!(remaining[0].delivery_id, db[0].delivery_id);

    client.close();
    handle.shutdown();
}

#[test]
fn m1_same_worker_clone_restore_does_not_clobber_parent_ring_cursor() {
    let dir = TempTestDir::new("clone-cursor-iso");
    let sock = dir.path().join("iso.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let _handle = daemon.start_unix(&sock).unwrap();

    // Parent (job 0:100) writes 10 items and reads 0..4 (cursor = 4).
    let mut parent = WardenDataClient::connect_unix(&sock, JobId::new(0, 100)).unwrap();
    let p_ring = parent.ring_create_or_open("shared-log", 128).unwrap();
    let msgs: Vec<Vec<u8>> = (0..10u32)
        .map(|i| format!("entry-{i}").into_bytes())
        .collect();
    parent.ring_append_batch(p_ring.ring_id, &msgs).unwrap();
    let first4 = parent.ring_fetch(p_ring.ring_id, 1, 4, 0).unwrap();
    assert_eq!(first4.next_seq, 4);

    // Snapshot taken at cursor 4.
    let parent_guardian = LeaseGuardian::new();
    let snap_bytes = DataSessionSnapshot::capture_from_session(&parent, &parent_guardian)
        .encode()
        .unwrap();

    // Parent continues advancing past the snapshot to cursor 7 (reads seq 4, 5, 6)!
    let next3 = parent.ring_fetch(p_ring.ring_id, 1, 3, 0).unwrap();
    assert_eq!((next3.start_seq, next3.next_seq), (4, 7));

    // Clone connects with a fresh job_id = 0:200 and restores the snapshot cursor (4) for the
    // SAME reader_id = 1!
    let mut clone_client = WardenDataClient::connect_unix(&sock, JobId::new(0, 200)).unwrap();
    let clone_guardian = LeaseGuardian::new();
    let restored = DataSessionSnapshot::decode(&snap_bytes)
        .unwrap()
        .restore_clone(JobId::new(0, 200), &clone_guardian);
    restored.apply_to_client(&mut clone_client).unwrap();

    // Clone reads 4..10 independently.
    let c_ring = clone_client.ring_create_or_open("shared-log", 0).unwrap();
    let clone_items = clone_client.ring_fetch(c_ring.ring_id, 1, 0, 0).unwrap();
    assert_eq!((clone_items.start_seq, clone_items.next_seq), (4, 10));
    assert_eq!(clone_items.items.len(), 6);
    assert_eq!(clone_items.items[0].payload, b"entry-4");

    // Parent's cursor MUST still be at 7 — NOT rewound to 4 or moved to 10!
    let parent_rest = parent.ring_fetch(p_ring.ring_id, 1, 0, 0).unwrap();
    assert_eq!((parent_rest.start_seq, parent_rest.next_seq), (7, 10));
    assert_eq!(parent_rest.items.len(), 3);
    assert_eq!(parent_rest.items[0].payload, b"entry-7");
    assert_eq!(parent_rest.items[2].payload, b"entry-9");

    parent.close();
    clone_client.close();
}

#[test]
fn m2_ring_fetch_small_max_bytes_returns_one_item_and_oversized_preserves_cursor() {
    use rvisor_worker_data::{DataResponse, WORKER_DATA_PROTO_VERSION, proto::decode_response};

    let ring = LocalRing::new(8).unwrap();
    ring.append(&[0x11u8; 100]);
    ring.append(&[0x22u8; 100]);

    // Small caller max_bytes=10 (< 100), but max_frame_bytes=4096 easily fits 1 entry:
    // MUST return 1 item cleanly instead of MessageTooLarge!
    let mut tx = Vec::new();
    ring.fetch_into_rvdr_frame(&mut tx, WORKER_DATA_PROTO_VERSION, 1, 1, 0, 10, 4096)
        .unwrap();
    let (_, resp) = decode_response(&tx).unwrap();
    match resp {
        DataResponse::RingFetched {
            start_seq,
            next_seq,
            items,
            ..
        } => {
            assert_eq!((start_seq, next_seq), (0, 1));
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].payload.len(), 100);
        }
        other => panic!("expected RingFetched, got {other:?}"),
    }

    // Now test an entry that genuinely exceeds max_frame_bytes: MUST fail with MessageTooLarge
    // without advancing reader cursor!
    let ring2 = LocalRing::new(4).unwrap();
    ring2.append(&[0x33u8; 512]);
    ring2.seek(9, SeekTarget::Exact(0)).unwrap();
    let err = ring2
        .fetch_into_rvdr_frame(&mut tx, WORKER_DATA_PROTO_VERSION, 2, 9, 0, 0, 256)
        .unwrap_err();
    assert!(matches!(err, WorkerDataError::MessageTooLarge { .. }));
    assert_eq!(ring2.reader_cursor(9), Some(0));

    // Also verify small max_bytes end-to-end through WardenDataClient + WorkerDataDaemon.
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_in_process();
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 5)).unwrap();
    let r = client.ring_create_or_open("small-max-bytes", 8).unwrap();
    client
        .ring_append_batch(r.ring_id, &[vec![0xAA; 128], vec![0xBB; 128]])
        .unwrap();
    let got1 = client.ring_fetch(r.ring_id, 1, 10, 16).unwrap();
    assert_eq!(got1.items.len(), 1);
    assert_eq!(got1.items[0].payload, vec![0xAA; 128]);
    let got2 = client.ring_fetch(r.ring_id, 1, 10, 16).unwrap();
    assert_eq!(got2.items.len(), 1);
    assert_eq!(got2.items[0].payload, vec![0xBB; 128]);
    client.close();
    handle.shutdown();
}

#[test]
fn m3_proto_error_utf8_truncation_and_decode_response_validation() {
    use rvisor_worker_data::{
        DataResponse, MAX_NAME_LEN, StatusCode, WORKER_DATA_PROTO_VERSION,
        proto::{
            MSG_KIND_RESPONSE, OP_PONG, OP_QUEUE_DELIVERIES, begin_frame, decode_response,
            encode_error_into, finish_frame,
        },
    };

    // Multi-byte UTF-8 error message > MAX_NAME_LEN truncates cleanly on char boundary.
    let huge_utf8 = "🦀".repeat(MAX_NAME_LEN); // 4 * 4096 = 16384 bytes
    let mut buf = Vec::new();
    encode_error_into(
        &mut buf,
        WORKER_DATA_PROTO_VERSION,
        42,
        StatusCode::Internal,
        &huge_utf8,
    )
    .unwrap();
    let (hdr, resp) = decode_response(&buf).unwrap();
    assert_eq!(hdr.req_id, 42);
    match resp {
        DataResponse::Error { code, message } => {
            assert_eq!(code, StatusCode::Internal as u16);
            assert!(message.len() <= MAX_NAME_LEN);
            assert!(message.len() >= MAX_NAME_LEN - 3);
            assert!(message.chars().all(|c| c == '🦀'));
        }
        other => panic!("expected Error response, got {other:?}"),
    }

    // Unsupported header.version rejected by decode_response.
    let mut bad_ver = Vec::new();
    begin_frame(&mut bad_ver, 99, MSG_KIND_RESPONSE, OP_PONG, 1);
    finish_frame(&mut bad_ver).unwrap();
    assert!(matches!(
        decode_response(&bad_ver),
        Err(WorkerDataError::UnsupportedVersion { found: 99, .. })
    ));

    // Inflated QueueDeliveries count with truncated body rejected BEFORE large allocation.
    let mut bad_q = Vec::new();
    begin_frame(
        &mut bad_q,
        WORKER_DATA_PROTO_VERSION,
        MSG_KIND_RESPONSE,
        OP_QUEUE_DELIVERIES,
        2,
    );
    bad_q.extend_from_slice(&50_000u32.to_le_bytes());
    finish_frame(&mut bad_q).unwrap();
    assert!(matches!(
        decode_response(&bad_q),
        Err(WorkerDataError::Protocol(_))
    ));
}

#[test]
fn m4_session_caps_hello_timeout_unlinked_socket_shutdown_and_client_timeout() {
    use std::os::unix::net::UnixListener;

    // 1) max_sessions counts a silent session (hello_timeout far out of reach here).
    let cfg = WorkerDataConfig {
        max_sessions: 2,
        hello_timeout: Duration::from_secs(600),
        session_poll_interval: Duration::from_millis(10),
        ..WorkerDataConfig::default()
    };
    let daemon = WorkerDataDaemon::new(cfg).unwrap();
    let handle = daemon.start_in_process();

    // Attach 1 silent endpoint (never sends Hello) + 1 active client => hits max_sessions = 2.
    let (silent_client_ep, silent_server_ep) =
        RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(silent_server_ep).unwrap();

    let (c1_ep, s1_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(s1_ep).unwrap();
    let mut c1 = WardenDataClient::connect_endpoint(c1_ep, JobId::new(0, 1)).unwrap();
    c1.ping().unwrap();

    // 3rd session MUST be rejected while 2 are active.
    let (_c3_ep, s3_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    assert!(matches!(
        handle.attach_endpoint(s3_ep),
        Err(WorkerDataError::InvalidRequest(_))
    ));
    assert_eq!(handle.stats().active_sessions, 2);
    c1.close();
    handle.shutdown();
    drop(silent_client_ep);

    // 1b) hello_timeout closes a silent session and frees its slot.
    let cfg = WorkerDataConfig {
        max_sessions: 1,
        hello_timeout: Duration::from_millis(80),
        session_poll_interval: Duration::from_millis(10),
        ..WorkerDataConfig::default()
    };
    let daemon = WorkerDataDaemon::new(cfg).unwrap();
    let handle = daemon.start_in_process();
    let (silent_client_ep, silent_server_ep) =
        RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(silent_server_ep).unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while handle.stats().active_sessions > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(handle.stats().active_sessions, 0);
    drop(silent_client_ep);

    // Now a new session attaches cleanly!
    let (c2_ep, s2_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(s2_ep).unwrap();
    let mut c2 = WardenDataClient::connect_endpoint(c2_ep, JobId::new(0, 2)).unwrap();
    c2.ping().unwrap();
    c2.close();
    handle.shutdown();

    // 2) Shutdown MUST NOT hang if the Unix socket file was externally unlinked!
    let dir = TempTestDir::new("unlink-shutdown");
    let sock = dir.path().join("ephemeral.sock");
    let daemon2 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle2 = daemon2.start_unix(&sock).unwrap();
    assert!(sock.exists());
    fs::remove_file(&sock).unwrap();
    let t_shut = Instant::now();
    handle2.shutdown();
    assert!(
        t_shut.elapsed() < Duration::from_secs(10),
        "shutdown hung after external socket unlink ({:?})",
        t_shut.elapsed()
    );

    // 3) Client connect_unix_with_config respects timeout when peer stalls before SCM_RIGHTS!
    // The peer holds the stream until the client gives up (or 30 s), so only the timeout can
    // end the connect early.
    let stall_dir = TempTestDir::new("stall-client");
    let stall_sock = stall_dir.path().join("stall.sock");
    let listener = UnixListener::bind(&stall_sock).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let accept_thread = thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            let _ = done_rx.recv_timeout(Duration::from_secs(30));
        }
    });
    let t_conn = Instant::now();
    let err = WardenDataClient::connect_unix_with_config(
        &stall_sock,
        JobId::new(0, 1),
        64,
        Some(Duration::from_millis(80)),
    )
    .unwrap_err();
    let conn_elapsed = t_conn.elapsed();
    drop(done_tx);
    assert!(
        conn_elapsed < Duration::from_secs(10),
        "client connect should time out promptly, elapsed {conn_elapsed:?}"
    );
    assert!(matches!(
        err,
        WardenDataError::Ring(_) | WardenDataError::Io(_) | WardenDataError::TimedOut
    ));
    accept_thread.join().unwrap();
}

#[test]
fn m3_shm_queue_push_batch_blocking_prevalidates_before_partial_send() {
    let cfg = RingConfig::new(4096, 64).unwrap();
    let (mut prod, mut cons) = create_local_shm_queue(cfg).unwrap();

    // Items 0..4 each fit in 64 bytes (and span >1 chunk), while item 4 is 64 bytes (+1 tag = 65 > 64).
    // Pre-validation MUST reject the entire call before publishing a single chunk!
    let batch: Vec<Vec<u8>> = vec![
        vec![0x11; 30],
        vec![0x22; 30],
        vec![0x33; 30],
        vec![0x44; 30],
        vec![0xFF; 64],
    ];
    assert!(matches!(
        prod.push_batch_blocking(&batch, Some(Duration::from_secs(1))),
        Err(WorkerDataError::MessageTooLarge { len: 65, max: 64 })
    ));
    let mut out = Vec::new();
    assert!(matches!(
        cons.try_pop(&mut out),
        Err(WorkerDataError::Ring(RingError::Empty))
    ));

    // Same guarantee for LocalShmQueueMultiProducer.
    let mut mp = prod.into_multi_producer();
    assert!(matches!(
        mp.push_batch_blocking(&batch, Some(Duration::from_secs(1))),
        Err(WorkerDataError::MessageTooLarge { len: 65, max: 64 })
    ));
    assert!(matches!(
        cons.try_pop(&mut out),
        Err(WorkerDataError::Ring(RingError::Empty))
    ));
}

#[test]
fn m7_local_ring_capacity_one_edge_cases() {
    use rvisor_worker_data::{DataResponse, WORKER_DATA_PROTO_VERSION, proto::decode_response};

    let ring = LocalRing::new(1).unwrap();
    assert_eq!(ring.capacity(), 1);
    assert_eq!(ring.allocated_slots(), 0);

    assert_eq!(ring.append(b"first"), 0);
    assert_eq!(ring.allocated_slots(), 1);
    assert_eq!((ring.earliest_seq(), ring.tail_seq()), (0, 1));

    // Reader 1 reads seq 0; reader 2 never reads yet.
    let f0 = ring.fetch(1, 0, 0).unwrap();
    assert_eq!(f0.items.len(), 1);
    assert_eq!(f0.items[0].payload, b"first");

    // Second append overwrites slot 0 (earliest advances to 1, tail = 2).
    assert_eq!(ring.append(b"second"), 1);
    assert_eq!(ring.allocated_slots(), 1);
    assert_eq!((ring.earliest_seq(), ring.tail_seq()), (1, 2));

    // Reader 1 (at 1) reads seq 1 cleanly via fetch_into_rvdr_frame.
    let mut tx = Vec::new();
    ring.fetch_into_rvdr_frame(&mut tx, WORKER_DATA_PROTO_VERSION, 1, 1, 0, 0, 4096)
        .unwrap();
    let (_, resp) = decode_response(&tx).unwrap();
    match resp {
        DataResponse::RingFetched {
            start_seq,
            next_seq,
            items,
            ..
        } => {
            assert_eq!((start_seq, next_seq), (1, 2));
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].payload, b"second");
        }
        other => panic!("expected RingFetched, got {other:?}"),
    }

    // Third append makes reader 1 (at 2) still valid, then fourth append lags reader 1!
    assert_eq!(ring.append(b"third"), 2);
    assert_eq!(ring.append(b"fourth"), 3);
    assert!(matches!(
        ring.fetch(1, 0, 0),
        Err(WorkerDataError::RingLagged {
            requested_seq: 2,
            earliest_seq: 3,
            tail_seq: 4
        })
    ));
    assert_eq!(ring.seek(1, SeekTarget::Earliest).unwrap(), (3, 3, 4));
    let f3 = ring.fetch(1, 0, 0).unwrap();
    assert_eq!(f3.items.len(), 1);
    assert_eq!(f3.items[0].payload, b"fourth");
}

#[test]
fn m7_adversarial_malformed_rvdr_frames_against_daemon() {
    use rvisor_worker_data::{
        DataResponse, StatusCode, WORKER_DATA_PROTO_VERSION,
        proto::{
            MSG_KIND_REQUEST, MSG_KIND_RESPONSE, OP_HELLO, OP_PING, begin_frame, decode_response,
            finish_frame,
        },
    };

    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_in_process();

    let send_raw_expect_error = |frames: Vec<Vec<u8>>, expected_code: StatusCode| {
        let (mut client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
        handle.attach_endpoint(server_ep).unwrap();
        let mut rx = Vec::new();
        for (idx, frame) in frames.iter().enumerate() {
            client_ep
                .send_blocking(frame, Some(Duration::from_secs(2)))
                .unwrap();
            client_ep
                .recv_blocking(&mut rx, Some(Duration::from_secs(2)))
                .unwrap();
            let (_, resp) = decode_response(&rx).unwrap();
            if idx + 1 == frames.len() {
                match resp {
                    DataResponse::Error { code, .. } => assert_eq!(code, expected_code as u16),
                    other => panic!("expected Error({expected_code:?}), got {other:?}"),
                }
            }
        }
        client_ep.close();
    };

    let valid_hello = || {
        let mut f = Vec::new();
        begin_frame(
            &mut f,
            WORKER_DATA_PROTO_VERSION,
            MSG_KIND_REQUEST,
            OP_HELLO,
            1,
        );
        f.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
        f.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
        f.extend_from_slice(&JobId::new(0, 55).to_le_bytes());
        finish_frame(&mut f).unwrap();
        f
    };

    // 1) Bad magic.
    send_raw_expect_error(vec![b"NOPE0123456789abcdef".to_vec()], StatusCode::Protocol);
    // 2) Truncated header (< 20 bytes).
    send_raw_expect_error(vec![b"RVDR\x02\x00".to_vec()], StatusCode::Protocol);
    // 3) Wrong msg_kind (response sent as request).
    let mut bad_kind = Vec::new();
    begin_frame(
        &mut bad_kind,
        WORKER_DATA_PROTO_VERSION,
        MSG_KIND_RESPONSE,
        OP_HELLO,
        1,
    );
    finish_frame(&mut bad_kind).unwrap();
    send_raw_expect_error(vec![bad_kind], StatusCode::Protocol);
    // 4) Non-Hello first request.
    let mut first_ping = Vec::new();
    begin_frame(
        &mut first_ping,
        WORKER_DATA_PROTO_VERSION,
        MSG_KIND_REQUEST,
        OP_PING,
        1,
    );
    finish_frame(&mut first_ping).unwrap();
    send_raw_expect_error(vec![first_ping], StatusCode::Protocol);
    // 5) Unsupported Hello version range.
    let mut bad_hello_ver = Vec::new();
    begin_frame(&mut bad_hello_ver, 99, MSG_KIND_REQUEST, OP_HELLO, 1);
    bad_hello_ver.extend_from_slice(&99u16.to_le_bytes());
    bad_hello_ver.extend_from_slice(&100u16.to_le_bytes());
    bad_hello_ver.extend_from_slice(&JobId::new(0, 1).to_le_bytes());
    finish_frame(&mut bad_hello_ver).unwrap();
    send_raw_expect_error(vec![bad_hello_ver], StatusCode::UnsupportedVersion);
    // 6) Duplicate Hello after Hello.
    send_raw_expect_error(vec![valid_hello(), valid_hello()], StatusCode::Protocol);
    // 7) Mismatched version after Hello.
    let mut bad_post_ver = Vec::new();
    begin_frame(&mut bad_post_ver, 99, MSG_KIND_REQUEST, OP_PING, 2);
    finish_frame(&mut bad_post_ver).unwrap();
    send_raw_expect_error(
        vec![valid_hello(), bad_post_ver],
        StatusCode::UnsupportedVersion,
    );
    // 8) Unknown opcode after Hello.
    let mut bad_op = Vec::new();
    begin_frame(
        &mut bad_op,
        WORKER_DATA_PROTO_VERSION,
        MSG_KIND_REQUEST,
        0x7E,
        2,
    );
    finish_frame(&mut bad_op).unwrap();
    send_raw_expect_error(vec![valid_hello(), bad_op], StatusCode::Protocol);
    // 9) Trailing bytes on OP_PING after Hello.
    let mut trailing_ping = Vec::new();
    begin_frame(
        &mut trailing_ping,
        WORKER_DATA_PROTO_VERSION,
        MSG_KIND_REQUEST,
        OP_PING,
        2,
    );
    trailing_ping.push(0xAA);
    finish_frame(&mut trailing_ping).unwrap();
    send_raw_expect_error(vec![valid_hello(), trailing_ping], StatusCode::Protocol);

    // Daemon must remain completely healthy for legitimate clients afterward!
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    let mut healthy = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 999)).unwrap();
    healthy.ping().unwrap();
    let r = healthy.ring_create_or_open("post-adversarial", 8).unwrap();
    healthy.ring_append(r.ring_id, b"alive").unwrap();
    let got = healthy.ring_fetch(r.ring_id, 1, 1, 0).unwrap();
    assert_eq!(got.items.len(), 1);
    assert_eq!(got.items[0].payload, b"alive");
    healthy.close();
    handle.shutdown();
}

// ===========================================================================
// P2.7: Daemon Upgrade/Restart Continuity, Inode-Safe Unlink & State Handover
// ===========================================================================

#[test]
fn daemon_restart_inode_safe_unlink_and_zero_session_leak() {
    use std::sync::atomic::AtomicBool;

    let tmp = TempTestDir::new("p27-inode-unlink");
    let sock_path = tmp.path().join("worker-data.sock");

    // Part A: Rebind at the same path while v1 is still running; shutting down v1 must NOT
    // unlink v2's freshly bound socket inode, and all v1 sessions must exit promptly.
    let v1 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let h1 = v1.start_unix(&sock_path).unwrap();

    let mut c1a = WardenDataClient::connect_unix(&sock_path, JobId::new(0, 101)).unwrap();
    let mut c1b = WardenDataClient::connect_unix(&sock_path, JobId::new(0, 102)).unwrap();
    c1a.ping().unwrap();
    c1b.ping().unwrap();
    assert_eq!(h1.stats().active_sessions, 2);

    // v2 binds a fresh socket inode at the same path.
    let v2 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let h2 = v2.start_unix(&sock_path).unwrap();

    // Shut down v1 with a bounded timeout -> all session threads exit promptly and v2's socket
    // remains intact on disk.
    assert!(
        h1.shutdown_with_timeout(Duration::from_secs(2)),
        "v1 should drain and join all threads within 2s"
    );
    assert_eq!(h1.stats().active_sessions, 0);
    assert!(
        sock_path.exists(),
        "v1 shutdown must NOT unlink v2's freshly bound socket inode"
    );

    // Connected v1 clients immediately observe peer close (never hanging waiting for replies).
    assert!(c1a.is_closed());
    assert!(matches!(c1a.ping(), Err(WardenDataError::Closed)));
    assert!(matches!(c1b.ping(), Err(WardenDataError::Closed)));
    drop(c1a);
    drop(c1b);

    // New clients connect cleanly to v2 on the same socket path.
    let mut c2 = WardenDataClient::connect_unix(&sock_path, JobId::new(0, 201)).unwrap();
    c2.ping().unwrap();
    assert_eq!(h2.stats().active_sessions, 1);

    // Part B: Side-by-side listener handover via `handover()` + `bind_with_listener()`.
    let (handed_listener, handed_path) = h2.handover().unwrap();
    assert_eq!(handed_path.as_deref(), Some(sock_path.as_path()));
    let h3 = WorkerDataDaemon::bind_with_listener(
        handed_listener,
        handed_path,
        WorkerDataConfig::default(),
    )
    .unwrap();

    // Shutting down v2 after handover must NOT unlink the handed-over socket!
    assert!(h2.shutdown_with_timeout(Duration::from_secs(2)));
    assert_eq!(h2.stats().active_sessions, 0);
    assert!(
        sock_path.exists(),
        "v2 shutdown after handover must NOT unlink v3's adopted socket"
    );
    assert!(matches!(c2.ping(), Err(WardenDataError::Closed)));
    drop(c2);

    // New clients connect cleanly to v3 via the adopted listener FD.
    let mut c3 = WardenDataClient::connect_unix(&sock_path, JobId::new(0, 301)).unwrap();
    c3.ping().unwrap();
    assert_eq!(h3.stats().active_sessions, 1);

    // Verify `serve_until` stops cleanly and unlinks the owned socket when v3 shuts down.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_trigger = Arc::clone(&stop);
    let waiter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        stop_trigger.store(true, Ordering::Release);
    });
    h3.serve_until(&stop);
    waiter.join().unwrap();
    assert_eq!(h3.stats().active_sessions, 0);
    assert!(
        !sock_path.exists(),
        "final owner v3 should unlink its own socket on clean shutdown"
    );
    assert!(matches!(c3.ping(), Err(WardenDataError::Closed)));
}

#[test]
fn daemon_side_by_side_upgrade_preserves_ring_and_queue_state() {
    let tmp = TempTestDir::new("p27-state-handover");
    let sock_path = tmp.path().join("upgrade.sock");

    let v1 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let h1 = v1.start_unix(&sock_path).unwrap();

    let mut c1 = WardenDataClient::connect_unix(&sock_path, JobId::new(0, 42)).unwrap();

    // 1. Populate a bounded LocalRing with capacity 4 and wrap around (6 appends -> retained [2..6)).
    let ring = c1.ring_create_or_open("events", 4).unwrap();
    let append_ack = c1
        .ring_append_batch(
            ring.ring_id,
            &[b"e0".as_slice(), b"e1", b"e2", b"e3", b"e4", b"e5"],
        )
        .unwrap();
    assert_eq!(append_ack.first_seq, 0);
    assert_eq!(append_ack.last_seq, 5);
    assert_eq!(append_ack.tail_seq, 6);

    // Advance reader 1 to seq=4 (reads e2, e3); reader 2 reads nothing yet (cursor at earliest=2).
    let r1_pre = c1.ring_fetch(ring.ring_id, 1, 2, 0).unwrap();
    assert_eq!(r1_pre.start_seq, 2);
    assert_eq!(r1_pre.next_seq, 4);
    assert_eq!(r1_pre.items.len(), 2);
    assert_eq!(r1_pre.items[0].payload, b"e2");
    assert_eq!(r1_pre.items[1].payload, b"e3");

    // Explicitly register reader 2 at earliest (seq=2).
    let r2_seek = c1
        .ring_seek(ring.ring_id, 2, WardenSeekTarget::Earliest)
        .unwrap();
    assert_eq!(r2_seek.cursor, 2);

    // 2. Populate a LocalMultiReaderQueue with 4 items, claiming 1 (1 in-flight + 3 ready).
    let queue = c1
        .queue_create_or_open("jobs", 16, Duration::from_secs(30))
        .unwrap();
    let put_ack = c1
        .queue_put_batch(queue.queue_id, &[b"j0".as_slice(), b"j1", b"j2", b"j3"])
        .unwrap();
    assert_eq!(put_ack.count, 4);
    let claimed_v1 = c1
        .queue_get(queue.queue_id, 7, 1, Duration::from_secs(30))
        .unwrap();
    assert_eq!(claimed_v1.len(), 1);
    assert_eq!(claimed_v1[0].payload, b"j0");
    let inflight_delivery_id = claimed_v1[0].delivery_id;

    // 3. Export snapshot, hand over listener, start v2 with imported state, and shut down v1.
    let snap = h1.export_state();
    let (listener, path) = h1.handover().unwrap();
    let h2 =
        WorkerDataDaemon::bind_with_listener(listener, path, WorkerDataConfig::default()).unwrap();
    h2.import_state(snap).unwrap();
    assert!(h1.shutdown_with_timeout(Duration::from_secs(2)));
    assert_eq!(h1.stats().active_sessions, 0);
    drop(c1);

    // 4. Connect a new client with the same job_id=0:42 to v2 and verify ZERO data loss!
    let mut c2 = WardenDataClient::connect_unix(&sock_path, JobId::new(0, 42)).unwrap();

    let ring2 = c2.ring_create_or_open("events", 4).unwrap();
    assert_eq!(ring2.ring_id, ring.ring_id);
    assert_eq!(ring2.earliest_seq, 2);
    assert_eq!(ring2.tail_seq, 6);
    assert_eq!(ring2.capacity, 4);

    // Reader 1 resumes right at seq=4!
    let r1_post = c2.ring_fetch(ring2.ring_id, 1, 10, 0).unwrap();
    assert_eq!(r1_post.start_seq, 4);
    assert_eq!(r1_post.next_seq, 6);
    assert_eq!(r1_post.items.len(), 2);
    assert_eq!(r1_post.items[0].seq, 4);
    assert_eq!(r1_post.items[0].payload, b"e4");
    assert_eq!(r1_post.items[1].seq, 5);
    assert_eq!(r1_post.items[1].payload, b"e5");

    // Reader 2 sees all 4 retained entries [2..6)!
    let r2_post = c2.ring_fetch(ring2.ring_id, 2, 10, 0).unwrap();
    assert_eq!(r2_post.start_seq, 2);
    assert_eq!(r2_post.next_seq, 6);
    let r2_payloads: Vec<&[u8]> = r2_post.items.iter().map(|e| e.payload.as_slice()).collect();
    assert_eq!(r2_payloads, vec![b"e2".as_slice(), b"e3", b"e4", b"e5"]);

    // Appending after wraparound handover continues monotonically at seq=6!
    let post_append = c2.ring_append(ring2.ring_id, b"e6").unwrap();
    assert_eq!(post_append.first_seq, 6);
    assert_eq!(post_append.tail_seq, 7);
    let r1_next = c2.ring_fetch(ring2.ring_id, 1, 10, 0).unwrap();
    assert_eq!(r1_next.items.len(), 1);
    assert_eq!(r1_next.items[0].seq, 6);
    assert_eq!(r1_next.items[0].payload, b"e6");

    // Queue state: in-flight delivery from v1 can be acked on v2, and all 3 ready items remain!
    let queue2 = c2
        .queue_create_or_open("jobs", 16, Duration::from_secs(30))
        .unwrap();
    assert_eq!(queue2.queue_id, queue.queue_id);
    assert_eq!(queue2.depth, 4);

    assert_eq!(
        c2.queue_ack(queue2.queue_id, &[inflight_delivery_id])
            .unwrap(),
        1
    );

    let ready_post = c2
        .queue_get(queue2.queue_id, 8, 10, Duration::from_secs(30))
        .unwrap();
    assert_eq!(ready_post.len(), 3);
    assert_eq!(ready_post[0].payload, b"j1");
    assert_eq!(ready_post[1].payload, b"j2");
    assert_eq!(ready_post[2].payload, b"j3");
    assert!(ready_post[0].delivery_id > inflight_delivery_id);
    assert_eq!(
        c2.queue_ack(
            queue2.queue_id,
            &ready_post.iter().map(|d| d.delivery_id).collect::<Vec<_>>()
        )
        .unwrap(),
        3
    );

    // Enqueueing a new item on v2 continues seq monotonically at 4.
    let post_put = c2.queue_put(queue2.queue_id, b"j4").unwrap();
    assert_eq!(post_put.first_seq, 4);

    c2.close();
    assert!(h2.shutdown_with_timeout(Duration::from_secs(2)));
}

// ===========================================================================
// 7. Full 80-bit JobId Identity Isolation & Handshake Validation (#1855)
// ===========================================================================

#[test]
fn colliding_folded_job_ids_isolate_ring_cursors_and_upstream_identity() {
    // Under the removed `(shard << 48) ^ sequence` fold, these two valid 80-bit JobIds
    // produced the exact same u64 (`1`).
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(1, 281_474_976_710_657);
    assert_eq!((u64::from(job_a.shard) << 48) ^ job_a.sequence, 1);
    assert_eq!((u64::from(job_b.shard) << 48) ^ job_b.sequence, 1);
    assert_ne!(job_a, job_b);
    // Same sequence as job A on another shard: one key if the shard were dropped.
    let job_c = JobId::new(1, 1);

    let dir = TempTestDir::new("job-id-collision");
    let sock = dir.path().join("relay.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(Arc::new(EchoUpstreamRelay));
    let handle = daemon.start_unix(&sock).unwrap();

    let mut client_a = WardenDataClient::connect_unix(&sock, job_a).unwrap();
    let mut client_b = WardenDataClient::connect_unix(&sock, job_b).unwrap();

    let ring_a = client_a.ring_create_or_open("shared-ring", 32).unwrap();
    let ring_b = client_b.ring_create_or_open("shared-ring", 32).unwrap();
    assert_eq!(ring_a.ring_id, ring_b.ring_id);

    let entries: Vec<Vec<u8>> = (0..8u32).map(|i| format!("msg-{i}").into_bytes()).collect();
    client_a
        .ring_append_batch(ring_a.ring_id, &entries)
        .unwrap();

    // Both jobs share the same reader_id on the same ring.
    const SHARED_READER_ID: u64 = 7;

    // Job A fetches 2 items [0, 2); Job B must still start at 0 and fetch [0, 5).
    let a1 = client_a
        .ring_fetch(ring_a.ring_id, SHARED_READER_ID, 2, 0)
        .unwrap();
    assert_eq!((a1.start_seq, a1.next_seq), (0, 2));
    assert_eq!(a1.items[0].payload, b"msg-0");
    assert_eq!(a1.items[1].payload, b"msg-1");

    let b1 = client_b
        .ring_fetch(ring_b.ring_id, SHARED_READER_ID, 5, 0)
        .unwrap();
    assert_eq!((b1.start_seq, b1.next_seq), (0, 5));
    assert_eq!(b1.items[0].payload, b"msg-0");
    assert_eq!(b1.items[4].payload, b"msg-4");

    // Job C starts at 0 as well and fetches [0, 3).
    let mut client_c = WardenDataClient::connect_unix(&sock, job_c).unwrap();
    let ring_c = client_c.ring_create_or_open("shared-ring", 32).unwrap();
    assert_eq!(ring_c.ring_id, ring_a.ring_id);
    let c1 = client_c
        .ring_fetch(ring_c.ring_id, SHARED_READER_ID, 3, 0)
        .unwrap();
    assert_eq!((c1.start_seq, c1.next_seq), (0, 3));

    // Job A fetches next item -> seq 2 (unaffected by Job B advancing to 5).
    let a2 = client_a
        .ring_fetch(ring_a.ring_id, SHARED_READER_ID, 1, 0)
        .unwrap();
    assert_eq!((a2.start_seq, a2.next_seq), (2, 3));
    assert_eq!(a2.items[0].payload, b"msg-2");

    // Job B seeks back to Earliest (0) and reads 1 item -> cursor 1; Job A must still be at 3.
    let b_seek = client_b
        .ring_seek(ring_b.ring_id, SHARED_READER_ID, WardenSeekTarget::Earliest)
        .unwrap();
    assert_eq!(b_seek.cursor, 0);
    let b2 = client_b
        .ring_fetch(ring_b.ring_id, SHARED_READER_ID, 1, 0)
        .unwrap();
    assert_eq!((b2.start_seq, b2.next_seq), (0, 1));

    let a3 = client_a
        .ring_fetch(ring_a.ring_id, SHARED_READER_ID, 1, 0)
        .unwrap();
    assert_eq!((a3.start_seq, a3.next_seq), (3, 4));
    assert_eq!(a3.items[0].payload, b"msg-3");

    // Reconnect Job A: its cursor resumes at 4 while Job B remains at 1.
    client_a.close();
    let mut client_a_reconnected = WardenDataClient::connect_unix(&sock, job_a).unwrap();
    let ring_a2 = client_a_reconnected
        .ring_create_or_open("shared-ring", 0)
        .unwrap();
    let a4 = client_a_reconnected
        .ring_fetch(ring_a2.ring_id, SHARED_READER_ID, 1, 0)
        .unwrap();
    assert_eq!((a4.start_seq, a4.next_seq), (4, 5));
    assert_eq!(a4.items[0].payload, b"msg-4");

    // Reconnect Job B: its cursor resumes at 1 (unaffected by Job A's reconnect and fetch).
    client_b.close();
    let mut client_b_reconnected = WardenDataClient::connect_unix(&sock, job_b).unwrap();
    let ring_b2 = client_b_reconnected
        .ring_create_or_open("shared-ring", 0)
        .unwrap();
    let b3 = client_b_reconnected
        .ring_fetch(ring_b2.ring_id, SHARED_READER_ID, 1, 0)
        .unwrap();
    assert_eq!((b3.start_seq, b3.next_seq), (1, 2));
    assert_eq!(b3.items[0].payload, b"msg-1");

    // Upstream relay forwards each job's distinct full 80-bit JobId.
    let up_a = client_a_reconnected
        .upstream_relay(99, b"payload-a")
        .unwrap();
    let up_b = client_b_reconnected
        .upstream_relay(99, b"payload-b")
        .unwrap();
    assert_eq!(
        JobId::from_le_bytes(up_a[0..JobId::WIRE_LEN].try_into().unwrap()),
        job_a
    );
    assert_eq!(
        JobId::from_le_bytes(up_b[0..JobId::WIRE_LEN].try_into().unwrap()),
        job_b
    );
    assert_eq!(&up_a[JobId::WIRE_LEN + 8..], b"payload-a");
    assert_eq!(&up_b[JobId::WIRE_LEN + 8..], b"payload-b");
    let up_c = client_c.upstream_relay(99, b"payload-c").unwrap();
    assert_eq!(
        JobId::from_le_bytes(up_c[0..JobId::WIRE_LEN].try_into().unwrap()),
        job_c
    );

    // The state a daemon hands to its successor keeps one cursor per job.
    let snap = handle.export_state();
    let ring_snap = snap
        .rings
        .iter()
        .find(|r| r.name == "shared-ring")
        .expect("shared-ring in the exported state");
    let cursors: Vec<(JobId, u64, u64)> = ring_snap
        .state
        .cursors
        .iter()
        .map(|c| (c.job_id, c.reader_id, c.next_seq))
        .collect();
    // Exported in order of (shard, sequence).
    assert_eq!(
        cursors,
        [
            (job_a, SHARED_READER_ID, 5),
            (job_c, SHARED_READER_ID, 3),
            (job_b, SHARED_READER_ID, 2),
        ]
    );

    client_a_reconnected.close();
    client_b_reconnected.close();
    client_c.close();
    assert!(handle.shutdown_with_timeout(Duration::from_secs(2)));

    let sock2 = dir.path().join("relay-next.sock");
    let next = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle2 = next.start_unix(&sock2).unwrap();
    handle2.import_state(snap).unwrap();
    for (job, resume_at) in [(job_a, 5), (job_b, 2), (job_c, 3)] {
        let mut client = WardenDataClient::connect_unix(&sock2, job).unwrap();
        let ring = client.ring_create_or_open("shared-ring", 0).unwrap();
        let got = client
            .ring_fetch(ring.ring_id, SHARED_READER_ID, 1, 0)
            .unwrap();
        assert_eq!((got.start_seq, got.next_seq), (resume_at, resume_at + 1));
        client.close();
    }
    assert!(handle2.shutdown_with_timeout(Duration::from_secs(2)));
}

#[test]
fn rvdr_hello_decode_rejects_truncated_trailing_zero_and_old_version() {
    use rvisor_worker_data::{
        DataResponse, StatusCode,
        proto::{
            MSG_KIND_REQUEST, OP_HELLO, begin_frame, decode_request_view, decode_response,
            finish_frame,
        },
    };

    let build_hello = |hdr_ver: u16, min_ver: u16, max_ver: u16, id_bytes: &[u8]| {
        let mut f = Vec::new();
        begin_frame(&mut f, hdr_ver, MSG_KIND_REQUEST, OP_HELLO, 1);
        f.extend_from_slice(&min_ver.to_le_bytes());
        f.extend_from_slice(&max_ver.to_le_bytes());
        f.extend_from_slice(id_bytes);
        finish_frame(&mut f).unwrap();
        f
    };

    // 1) Truncated job_id (0, 8, and 9 bytes instead of 10).
    for truncated_len in [0usize, 8, 9] {
        let frame = build_hello(
            WORKER_DATA_PROTO_VERSION,
            WORKER_DATA_PROTO_VERSION,
            WORKER_DATA_PROTO_VERSION,
            &vec![1u8; truncated_len],
        );
        assert!(
            matches!(
                decode_request_view(&frame),
                Err(WorkerDataError::Protocol(_))
            ),
            "expected Protocol error for truncated id len={truncated_len}"
        );
    }

    // 2) Trailing bytes after the 10-byte job_id.
    let mut trailing_id = JobId::new(3, 42).to_le_bytes().to_vec();
    trailing_id.push(0xFF);
    let trailing_frame = build_hello(
        WORKER_DATA_PROTO_VERSION,
        WORKER_DATA_PROTO_VERSION,
        WORKER_DATA_PROTO_VERSION,
        &trailing_id,
    );
    assert!(matches!(
        decode_request_view(&trailing_frame),
        Err(WorkerDataError::Protocol(_))
    ));

    // 3) Invalid zero JobId (shard=0, sequence=0).
    let zero_frame = build_hello(
        WORKER_DATA_PROTO_VERSION,
        WORKER_DATA_PROTO_VERSION,
        WORKER_DATA_PROTO_VERSION,
        &JobId::ZERO.to_le_bytes(),
    );
    assert!(matches!(
        decode_request_view(&zero_frame),
        Err(WorkerDataError::InvalidRequest(_))
    ));

    // 4) Legacy v1 OP_HELLO (8-byte sandbox_id, min=1, max=1) is rejected as UnsupportedVersion.
    let legacy_v1 = build_hello(1, 1, 1, &42u64.to_le_bytes());
    assert!(matches!(
        decode_request_view(&legacy_v1),
        Err(WorkerDataError::UnsupportedVersion {
            found: 1,
            min: WORKER_DATA_PROTO_VERSION,
            max: WORKER_DATA_PROTO_VERSION
        })
    ));

    // Also verify end-to-end against a live WorkerDataDaemon over RingPair.
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_in_process();

    for (frame, expected) in [
        (
            build_hello(
                WORKER_DATA_PROTO_VERSION,
                WORKER_DATA_PROTO_VERSION,
                WORKER_DATA_PROTO_VERSION,
                &[1u8; 8],
            ),
            StatusCode::Protocol,
        ),
        (trailing_frame, StatusCode::Protocol),
        (zero_frame, StatusCode::InvalidRequest),
        (legacy_v1, StatusCode::UnsupportedVersion),
    ] {
        let (mut client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
        handle.attach_endpoint(server_ep).unwrap();
        client_ep
            .send_blocking(&frame, Some(Duration::from_secs(2)))
            .unwrap();
        let mut rx = Vec::new();
        client_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(2)))
            .unwrap();
        let (_, resp) = decode_response(&rx).unwrap();
        match resp {
            DataResponse::Error { code, .. } => assert_eq!(code, expected as u16),
            other => panic!("expected Error({expected:?}), got {other:?}"),
        }
        client_ep.close();
    }

    // WardenDataClient::connect_endpoint with JobId::ZERO fails with InvalidRequest.
    let (client_ep, server_ep) = RingPair::create(default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(server_ep).unwrap();
    assert!(matches!(
        WardenDataClient::connect_endpoint(client_ep, JobId::ZERO),
        Err(WardenDataError::InvalidRequest(_))
    ));

    assert!(handle.shutdown_with_timeout(Duration::from_secs(2)));
}

#[test]
fn fetch_accounts_for_guest_sequence_bytes_before_advancing_a_large_ring() {
    let ring = LocalRing::new(5).unwrap();
    // The RVDR representation fits the guest payload limit, but the guest's
    // per-item sequence numbers put the expanded representation over the limit.
    let limit = 16 * 1024 * 1024usize;
    let item = vec![0; (limit - 20 - 5 * 12) / 5 + 1];
    ring.append_batch_slices([&item[..]; 5].into_iter());
    let mut frame = Vec::new();
    ring.fetch_into_rvdr_frame(&mut frame, WORKER_DATA_PROTO_VERSION, 1, 9, 5, 0, 2 * limit)
        .unwrap();
    assert_eq!(ring.reader_cursor(9), Some(4));
    ring.fetch_into_rvdr_frame(&mut frame, WORKER_DATA_PROTO_VERSION, 2, 9, 5, 0, 2 * limit)
        .unwrap();
    assert_eq!(ring.reader_cursor(9), Some(5));
}
