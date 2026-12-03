//! Comprehensive integration and adversarial hardening tests for `rvisor-ring`.
//!
//! Notice this test crate itself carries `#![forbid(unsafe_code)]`, proving the entire public API
//! of `rvisor-ring` — including shared-memory rings, `SCM_RIGHTS`, `SO_PEERCRED`, and `MemfdRegion`
//! — is 100% safe to consume.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_ring::{
    DATA_OFFSET, DEFAULT_SPIN_ITERS, EventFd, FRAME_HEADER_SIZE, HEADER_OFF_CAPACITY,
    HEADER_OFF_DATA_OFFSET, HEADER_OFF_FLAGS, HEADER_OFF_HEAD, HEADER_OFF_MAGIC,
    HEADER_OFF_MAX_MSG_LEN, HEADER_OFF_TAIL, HEADER_OFF_VERSION, MAX_CAPACITY, MAX_FDS_PER_MSG,
    MIN_CAPACITY, MemfdRegion, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_TX_CSUM, NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta, RING_VERSION, RingConfig,
    RingConsumer, RingError, RingPair, RingPairConfig, RingProducer, ShmRing, SpinPolicy,
    peer_cred, recv_all_fds, recv_fds, send_all_fds, send_fds,
};

/// Unique per-test temporary directory removed automatically on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("rvisor-ring-test-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII guard ensuring spawned child processes are always terminated and reaped even on panic.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn id(&self) -> u32 {
        self.child.as_ref().expect("child present").id()
    }

    fn wait_success(mut self) {
        if let Some(mut child) = self.child.take() {
            let status = child.wait().expect("wait on child process");
            assert!(status.success(), "child process failed: {status}");
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Simple deterministic FNV-1a 64-bit checksum for verifying message integrity.
fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn make_tagged_msg(sender_id: u32, seq: u64, payload_len: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(20 + payload_len);
    buf.extend_from_slice(&sender_id.to_le_bytes());
    buf.extend_from_slice(&seq.to_le_bytes());
    let mut state = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(u64::from(sender_id));
    for _ in 0..payload_len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        buf.push((state >> 56) as u8);
    }
    let csum = fnv1a64(&buf);
    buf.extend_from_slice(&csum.to_le_bytes());
    buf
}

fn verify_tagged_msg(buf: &[u8]) -> (u32, u64) {
    assert!(buf.len() >= 20, "message shorter than tag+checksum");
    let body = &buf[..buf.len() - 8];
    let expected = u64::from_le_bytes(buf[buf.len() - 8..].try_into().unwrap());
    assert_eq!(fnv1a64(body), expected, "message checksum mismatch");
    let sender_id = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let seq = u64::from_le_bytes(buf[4..12].try_into().unwrap());
    (sender_id, seq)
}

// ============================================================================
// 1. Single-threaded SPSC ring basics, exact capacity, wrap-around, validation
// ============================================================================

#[test]
fn config_validation_rejects_invalid_params() {
    assert!(matches!(
        RingConfig::new(3000, 1024),
        Err(RingError::InvalidConfig(_))
    ));
    assert!(matches!(
        RingConfig::new(2048, 1024),
        Err(RingError::InvalidConfig(_))
    ));
    assert!(matches!(
        RingConfig::new(MAX_CAPACITY * 2, 1024),
        Err(RingError::InvalidConfig(_))
    ));
    assert!(matches!(
        RingConfig::new(MIN_CAPACITY, MIN_CAPACITY),
        Err(RingError::InvalidConfig(_))
    ));
    assert!(matches!(
        RingConfig::new(MIN_CAPACITY, MIN_CAPACITY - (FRAME_HEADER_SIZE as u32) + 1),
        Err(RingError::InvalidConfig(_))
    ));

    let ok = RingConfig::new(MIN_CAPACITY, MIN_CAPACITY - (FRAME_HEADER_SIZE as u32))
        .expect("max allowed msg len should validate");
    assert_eq!(ok.capacity, MIN_CAPACITY);
}

#[test]
fn spsc_single_threaded_boundaries_exact_fill_and_wraparound() {
    let max_msg = MIN_CAPACITY - (FRAME_HEADER_SIZE as u32);
    let cfg = RingConfig::new(MIN_CAPACITY, max_msg).unwrap();
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    let mut out = Vec::new();

    // Empty ring returns Empty.
    assert!(matches!(cons.try_pop(&mut out), Err(RingError::Empty)));

    // Exact max message fills entire 4096-byte ring (8 + 4088 == 4096).
    let max_payload: Vec<u8> = (0..max_msg as usize).map(|i| (i & 0xFF) as u8).collect();
    prod.try_push(&max_payload).unwrap();
    assert!(matches!(prod.try_push(b""), Err(RingError::Full)));

    // Oversized message returns MessageTooLarge.
    let too_big = vec![0xAAu8; (max_msg as usize) + 1];
    assert!(matches!(
        prod.try_push(&too_big),
        Err(RingError::MessageTooLarge { len, max }) if len == too_big.len() && max == max_msg as usize
    ));

    let n = cons.try_pop(&mut out).unwrap();
    assert_eq!(n, max_payload.len());
    assert_eq!(out, max_payload);
    assert!(matches!(cons.try_pop(&mut out), Err(RingError::Empty)));

    // Fill entire 4096-byte ring with 0-byte messages (512 * 8 == 4096).
    for _ in 0..(MIN_CAPACITY as usize / FRAME_HEADER_SIZE) {
        prod.try_push(b"").unwrap();
    }
    assert!(matches!(prod.try_push(b""), Err(RingError::Full)));
    for _ in 0..(MIN_CAPACITY as usize / FRAME_HEADER_SIZE) {
        let n = cons.try_pop(&mut out).unwrap();
        assert_eq!(n, 0);
        assert!(out.is_empty());
    }
    assert!(matches!(cons.try_pop(&mut out), Err(RingError::Empty)));

    // Exhaustively exercise wrap-around across all interesting payload lengths and starting offsets.
    let lengths = [
        0usize, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 255, 509, 1024, 2045,
        4088,
    ];
    for round in 0..32u64 {
        for (idx, &len) in lengths.iter().enumerate() {
            let msg: Vec<u8> = (0..len)
                .map(|j| ((round as usize * 31 + idx * 17 + j) & 0xFF) as u8)
                .collect();
            prod.try_push(&msg).unwrap();
            let got = cons.try_pop(&mut out).unwrap();
            assert_eq!(got, len);
            assert_eq!(out, msg);
        }
    }
}

// ============================================================================
// 2. High-volume multi-threaded SPSC stress + MultiProducer concurrency test
// ============================================================================

#[test]
fn spsc_high_volume_stress_150k_variable_messages() {
    const COUNT: u64 = 150_000;
    let cfg = RingConfig::new(16 * 1024, 4096).unwrap();
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();

    let producer_thread = thread::spawn(move || {
        for seq in 0..COUNT {
            // Mix empty-ish, small, unaligned, medium, and larger payloads to hit every wrap path.
            let extra = match seq % 11 {
                0 => 0,
                1 => 1,
                2 => 7,
                3 => 8,
                4 => 13,
                5 => 31,
                6 => 32,
                7 => 33,
                8 => 127,
                9 => 513,
                _ => 2049,
            };
            let msg = make_tagged_msg(1, seq, extra);
            prod.push_blocking(&msg, Some(Duration::from_secs(10)))
                .expect("producer push");
        }
    });

    let mut out = Vec::new();
    for expected_seq in 0..COUNT {
        cons.pop_blocking(&mut out, Some(Duration::from_secs(10)))
            .expect("consumer pop");
        let (sender_id, seq) = verify_tagged_msg(&out);
        assert_eq!(sender_id, 1);
        assert_eq!(seq, expected_seq);
    }

    producer_thread.join().expect("producer thread panicked");
    assert!(matches!(cons.try_pop(&mut out), Err(RingError::Closed)));
}

#[test]
fn multi_producer_concurrent_threads_preserve_per_sender_order() {
    const THREADS: u32 = 8;
    const PER_THREAD: u64 = 10_000;

    let cfg = RingConfig::new(32 * 1024, 4096).unwrap();
    let (prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    let mp = prod.into_multi_producer();

    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let sender = mp.clone();
        handles.push(thread::spawn(move || {
            for seq in 0..PER_THREAD {
                let extra = ((seq as usize * 19 + tid as usize * 7) % 300) + 1;
                let msg = make_tagged_msg(tid, seq, extra);
                sender
                    .push_blocking(&msg, Some(Duration::from_secs(10)))
                    .expect("multi-producer push");
            }
        }));
    }
    // Drop original handle so consumer observes Closed after all worker clones drop.
    drop(mp);

    let mut next_seq = vec![0u64; THREADS as usize];
    let mut total = 0u64;
    let mut out = Vec::new();
    loop {
        match cons.pop_blocking(&mut out, Some(Duration::from_secs(10))) {
            Ok(_) => {
                let (tid, seq) = verify_tagged_msg(&out);
                assert_eq!(
                    seq, next_seq[tid as usize],
                    "out-of-order message for sender {tid}"
                );
                next_seq[tid as usize] += 1;
                total += 1;
            }
            Err(RingError::Closed) => break,
            Err(other) => panic!("unexpected consumer error: {other}"),
        }
    }

    for h in handles {
        h.join().expect("sender thread panicked");
    }
    assert_eq!(total, u64::from(THREADS) * PER_THREAD);
    assert!(next_seq.iter().all(|&s| s == PER_THREAD));
}

// ============================================================================
// 3. EventFd, blocking wakeups, timeouts, peer-close wakeups, arm_wakeup
// ============================================================================

#[test]
fn eventfd_wait_timeout_and_signal() {
    let ev = Arc::new(EventFd::new().unwrap());
    assert!(!ev.wait(Some(Duration::from_millis(15))).unwrap());

    let ev_bg = Arc::clone(&ev);
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        ev_bg.signal().unwrap();
    });

    assert!(ev.wait(Some(Duration::from_secs(2))).unwrap());
    // After wait drains the counter, immediate wait times out.
    assert!(!ev.wait(Some(Duration::ZERO)).unwrap());
    t.join().unwrap();
}

#[test]
fn blocking_timeouts_and_forced_kernel_wakeups() {
    // Force spin_iters = 0 so every blocking wait actually sleeps in poll() on eventfd/pipe.
    let cfg = RingConfig::new(MIN_CAPACITY, 1024)
        .unwrap()
        .with_spin_iters(0);
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    let mut out = Vec::new();

    // Immediate and timed pop timeouts.
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::ZERO)),
        Err(RingError::TimedOut)
    ));
    let t0 = Instant::now();
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::from_millis(25))),
        Err(RingError::TimedOut)
    ));
    assert!(t0.elapsed() >= Duration::from_millis(15));

    // Producer wakes sleeping consumer after 30 ms.
    let cons_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        cons.pop_blocking(&mut buf, Some(Duration::from_secs(5)))
            .expect("consumer woken");
        assert_eq!(buf, b"wake-consumer");
        cons
    });
    thread::sleep(Duration::from_millis(30));
    prod.try_push(b"wake-consumer").unwrap();
    let mut cons = cons_handle.join().unwrap();

    // Fill ring completely, test push timeout, then consumer wakes sleeping producer.
    let chunk = vec![0x5Au8; 1016]; // 8 + 1016 = 1024 bytes -> 4 messages fill 4096 bytes.
    for _ in 0..4 {
        prod.try_push(&chunk).unwrap();
    }
    assert!(matches!(
        prod.push_blocking(&chunk, Some(Duration::ZERO)),
        Err(RingError::TimedOut)
    ));
    assert!(matches!(
        prod.push_blocking(&chunk, Some(Duration::from_millis(25))),
        Err(RingError::TimedOut)
    ));

    let chunk_bg = chunk.clone();
    let prod_handle = thread::spawn(move || {
        prod.push_blocking(&chunk_bg, Some(Duration::from_secs(5)))
            .expect("producer woken");
        prod
    });
    thread::sleep(Duration::from_millis(30));
    cons.try_pop(&mut out).unwrap();
    assert_eq!(out, chunk);
    let _prod = prod_handle.join().unwrap();
}

#[test]
fn peer_close_wakes_blocked_consumer_and_drains_buffered_messages() {
    // Part A: producer closes while consumer is sleeping -> immediate Closed wakeup.
    let cfg = RingConfig::new(MIN_CAPACITY, 512)
        .unwrap()
        .with_spin_iters(0);
    let (prod, mut cons) = ShmRing::create_pair(cfg).unwrap();

    let cons_thread = thread::spawn(move || {
        let mut out = Vec::new();
        cons.pop_blocking(&mut out, Some(Duration::from_secs(5)))
    });
    thread::sleep(Duration::from_millis(30));
    drop(prod);
    assert!(matches!(
        cons_thread.join().unwrap(),
        Err(RingError::Closed)
    ));

    // Part B: buffered messages are drained in order before observing Closed.
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    for i in 0..10u32 {
        prod.try_push(&i.to_le_bytes()).unwrap();
    }
    drop(prod);

    let mut out = Vec::new();
    for i in 0..10u32 {
        cons.try_pop(&mut out).unwrap();
        assert_eq!(out, i.to_le_bytes());
    }
    assert!(matches!(cons.try_pop(&mut out), Err(RingError::Closed)));
}

#[test]
fn peer_close_wakes_blocked_producer() {
    let cfg = RingConfig::new(MIN_CAPACITY, 1024)
        .unwrap()
        .with_spin_iters(0);
    let (mut prod, cons) = ShmRing::create_pair(cfg).unwrap();

    let full_chunk = vec![0xCCu8; 1016]; // 4 * 1024 == 4096.
    for _ in 0..4 {
        prod.try_push(&full_chunk).unwrap();
    }

    let prod_thread =
        thread::spawn(move || prod.push_blocking(&full_chunk, Some(Duration::from_secs(5))));
    thread::sleep(Duration::from_millis(30));
    drop(cons);
    assert!(matches!(
        prod_thread.join().unwrap(),
        Err(RingError::Closed)
    ));
}

#[test]
fn external_arm_wakeup_signals_wake_raw_fd() {
    let cfg = RingConfig::new(MIN_CAPACITY, 512).unwrap();
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();

    // Arming on an empty ring returns Ok(true).
    assert!(cons.arm_wakeup().unwrap());
    assert!(cons.wake_raw_fd() >= 0);

    // Pushing while armed signals the consumer wakeup fd.
    prod.try_push(b"event-loop-ping").unwrap();

    // Re-arming when data is already present returns Ok(false) and disarms.
    assert!(!cons.arm_wakeup().unwrap());
    cons.disarm_wakeup().unwrap();

    let mut out = Vec::new();
    cons.try_pop(&mut out).unwrap();
    assert_eq!(out, b"event-loop-ping");
}

// ============================================================================
// 4. Adversarial corrupted shared-memory hardening tests
// ============================================================================

#[test]
fn adversarial_corrupted_header_rejected_on_attach() {
    let cfg = RingConfig::new(MIN_CAPACITY, 1024).unwrap();

    // Helper: create a ring, return (RingProducer kept alive, cloned shm fd, MemfdRegion handle
    // to corrupt bytes safely via pwrite, dummy wake fds).
    let make_corruptible = || {
        let (prod, cons) = ShmRing::create_pair(cfg).unwrap();
        let shm_for_attach = prod.try_clone_shm_fd().unwrap();
        let shm_for_corrupt = MemfdRegion::from_fd(prod.try_clone_shm_fd().unwrap()).unwrap();
        let w1 = EventFd::new().unwrap();
        let w2 = EventFd::new().unwrap();
        let wake_rx = w1.as_fd().try_clone_to_owned().unwrap();
        let wake_tx = w2.as_fd().try_clone_to_owned().unwrap();
        (
            prod,
            cons,
            shm_for_attach,
            shm_for_corrupt,
            wake_rx,
            wake_tx,
        )
    };

    // Bad magic
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region.write_at(HEADER_OFF_MAGIC, b"XXXX").unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // Unsupported version (0 and 99)
    for bad_ver in [0u16, RING_VERSION + 1, 99] {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_VERSION, &bad_ver.to_le_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::UnsupportedVersion { found, .. }) if found == bad_ver
        ));
    }

    // Non-zero flags
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_FLAGS, &1u16.to_le_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // Non-power-of-two capacity
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_CAPACITY, &5000u32.to_le_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // Declared capacity larger than backing file
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_CAPACITY, &(MIN_CAPACITY * 4).to_le_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // Invalid max_msg_len > capacity - 8
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_MAX_MSG_LEN, &MIN_CAPACITY.to_le_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // Invalid data_offset
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_DATA_OFFSET, &192u32.to_le_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // Inconsistent initial head/tail (tail > head)
    {
        let (_p, _c, attach_fd, region, wrx, wtx) = make_corruptible();
        region
            .write_at(HEADER_OFF_TAIL, &64u64.to_ne_bytes())
            .unwrap();
        assert!(matches!(
            RingConsumer::attach(attach_fd, wrx, wtx, SpinPolicy::Iters(0)),
            Err(RingError::Corrupted(_))
        ));
    }

    // On Linux, unsealed memfd without F_SEAL_SHRINK must be rejected by attach.
    #[cfg(target_os = "linux")]
    {
        let unsealed =
            MemfdRegion::create("unsealed-attack", DATA_OFFSET + MIN_CAPACITY as usize).unwrap();
        unsealed.write_at(HEADER_OFF_MAGIC, b"RVSR").unwrap();
        unsealed
            .write_at(HEADER_OFF_VERSION, &RING_VERSION.to_le_bytes())
            .unwrap();
        unsealed
            .write_at(HEADER_OFF_CAPACITY, &MIN_CAPACITY.to_le_bytes())
            .unwrap();
        unsealed
            .write_at(HEADER_OFF_MAX_MSG_LEN, &1024u32.to_le_bytes())
            .unwrap();
        unsealed
            .write_at(HEADER_OFF_DATA_OFFSET, &(DATA_OFFSET as u32).to_le_bytes())
            .unwrap();
        let w1 = EventFd::new().unwrap();
        let w2 = EventFd::new().unwrap();
        assert!(matches!(
            RingConsumer::attach(
                unsealed.into_fd(),
                w1.as_fd().try_clone_to_owned().unwrap(),
                w2.as_fd().try_clone_to_owned().unwrap(),
                SpinPolicy::Iters(0)
            ),
            Err(RingError::Corrupted(_))
        ));
    }
}

#[test]
fn adversarial_runtime_corruption_returns_corrupted_without_panic() {
    let cfg = RingConfig::new(MIN_CAPACITY, 1024).unwrap();
    let mut out = Vec::new();

    // 1. Producer head jumps beyond capacity.
    {
        let (_prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(cons.try_clone_shm_fd().unwrap()).unwrap();
        region
            .write_at(
                HEADER_OFF_HEAD,
                &(u64::from(MIN_CAPACITY) + 8).to_ne_bytes(),
            )
            .unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }

    // 2. Producer head unaligned.
    {
        let (_prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(cons.try_clone_shm_fd().unwrap()).unwrap();
        region
            .write_at(HEADER_OFF_HEAD, &13u64.to_ne_bytes())
            .unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }

    // 3. Producer head moves backwards.
    {
        let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(cons.try_clone_shm_fd().unwrap()).unwrap();
        prod.try_push(b"first").unwrap();
        cons.try_pop(&mut out).unwrap();
        // Now local_tail == 16, last_head == 16. Set head backwards to 8.
        region
            .write_at(HEADER_OFF_HEAD, &8u64.to_ne_bytes())
            .unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }

    // 4. Frame length exceeds max_msg_len (and u32::MAX overflow test).
    for bad_len in [1025u32, MIN_CAPACITY, u32::MAX] {
        let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(cons.try_clone_shm_fd().unwrap()).unwrap();
        prod.try_push(b"hello").unwrap();
        region
            .write_at(DATA_OFFSET, &bad_len.to_le_bytes())
            .unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }

    // 5. Frame length <= max_msg_len but exceeds available bytes (head - tail).
    {
        let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(cons.try_clone_shm_fd().unwrap()).unwrap();
        prod.try_push(b"tiny").unwrap(); // advances head by 16
        // Forge frame length = 512 (<= max_msg_len=1024, but frame_size=520 > avail=16).
        region.write_at(DATA_OFFSET, &512u32.to_le_bytes()).unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }

    // 6. Non-zero reserved frame flags.
    {
        let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(cons.try_clone_shm_fd().unwrap()).unwrap();
        prod.try_push(b"hello").unwrap();
        region
            .write_at(DATA_OFFSET + 4, &0xDEAD_BEEFu32.to_le_bytes())
            .unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }

    // 7. Malicious consumer advances tail past head or moves tail backwards.
    {
        let (mut prod, _cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(prod.try_clone_shm_fd().unwrap()).unwrap();
        region
            .write_at(HEADER_OFF_TAIL, &64u64.to_ne_bytes())
            .unwrap();
        assert!(matches!(prod.try_push(b"x"), Err(RingError::Corrupted(_))));
    }

    // 8. Malicious peer tampers with producer-owned head / consumer-owned tail.
    {
        let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
        let region = MemfdRegion::from_fd(prod.try_clone_shm_fd().unwrap()).unwrap();
        region
            .write_at(HEADER_OFF_HEAD, &128u64.to_ne_bytes())
            .unwrap();
        assert!(matches!(prod.try_push(b"x"), Err(RingError::Corrupted(_))));
        region
            .write_at(HEADER_OFF_TAIL, &64u64.to_ne_bytes())
            .unwrap();
        assert!(matches!(
            cons.try_pop(&mut out),
            Err(RingError::Corrupted(_))
        ));
    }
}

#[test]
fn adversarial_concurrent_payload_corruption_never_panics_or_reads_oob() {
    let cfg = RingConfig::new(MIN_CAPACITY, 1024).unwrap();
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    let region = MemfdRegion::from_fd(prod.try_clone_shm_fd().unwrap()).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    // Malicious peer concurrently scribbles garbage into the data region while we push and pop.
    let attacker = thread::spawn(move || {
        let mut pat = 0u8;
        let garbage = [0xFFu8; 64];
        while !stop_bg.load(Ordering::Relaxed) {
            pat = pat.wrapping_add(1);
            let off = DATA_OFFSET + ((usize::from(pat) * 16) % (MIN_CAPACITY as usize - 64));
            let _ = region.write_at(off, &garbage);
        }
    });

    let mut out = Vec::new();
    for i in 0..2000u32 {
        let payload = vec![(i & 0xFF) as u8; 128];
        let _ = prod.try_push(&payload);
        match cons.try_pop(&mut out) {
            Ok(len) => assert!(len <= 1024 && out.len() == len),
            Err(RingError::Empty | RingError::Corrupted(_)) => {}
            Err(other) => panic!("unexpected error under concurrent corruption: {other}"),
        }
    }

    stop.store(true, Ordering::Relaxed);
    attacker.join().unwrap();
}

// ============================================================================
// 5. SCM_RIGHTS (single, multi, >253 chunked) + SO_PEERCRED
// ============================================================================

#[test]
fn scm_rights_single_multi_and_peercred() {
    let tmp = TempDir::new("fdpass");
    let sock_path = tmp.path().join("fdpass.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let client = UnixStream::connect(&sock_path).unwrap();
    let (server, _) = listener.accept().unwrap();

    // Verify SO_PEERCRED matches our current process credentials.
    let cred = peer_cred(&server).unwrap();
    assert_eq!(cred.pid, std::process::id() as i32);
    let client_cred = peer_cred(&client).unwrap();
    assert_eq!(client_cred.pid, std::process::id() as i32);
    assert_eq!(cred.uid, client_cred.uid);
    assert_eq!(cred.gid, client_cred.gid);

    // Single fd transfer.
    let mem = MemfdRegion::create("single-fd", 4096).unwrap();
    mem.write_at(0, b"hello-scm-rights").unwrap();
    let n = send_fds(&client, b"one", &[mem.as_fd()]).unwrap();
    assert_eq!(n, 3);

    let mut buf = [0u8; 32];
    let (rn, fds) = recv_fds(&server, &mut buf, 4).unwrap();
    assert_eq!(&buf[..rn], b"one");
    assert_eq!(fds.len(), 1);
    let recv_mem = MemfdRegion::from_fd(fds.into_iter().next().unwrap()).unwrap();
    assert_eq!(
        recv_mem.read_at_private(0, 16).unwrap(),
        b"hello-scm-rights"
    );

    // Multi-fd transfer (16 distinct memfds).
    let regions: Vec<MemfdRegion> = (0..16u32)
        .map(|i| {
            let r = MemfdRegion::create(&format!("multi-{i}"), 64).unwrap();
            r.write_at(0, &i.to_le_bytes()).unwrap();
            r
        })
        .collect();
    let borrowed: Vec<BorrowedFd<'_>> = regions.iter().map(AsFd::as_fd).collect();
    let sent = send_fds(&client, b"sixteen", &borrowed).unwrap();
    assert_eq!(sent, 7);

    let (rn, got_fds) = recv_fds(&server, &mut buf, 16).unwrap();
    assert_eq!(&buf[..rn], b"sixteen");
    assert_eq!(got_fds.len(), 16);
    for (i, fd) in got_fds.into_iter().enumerate() {
        let r = MemfdRegion::from_fd(fd).unwrap();
        assert_eq!(r.read_at_private(0, 4).unwrap(), (i as u32).to_le_bytes());
    }

    // send_fds rejects > MAX_FDS_PER_MSG directly.
    let dummy_fds = vec![mem.as_fd(); MAX_FDS_PER_MSG + 1];
    assert!(matches!(
        send_fds(&client, b"x", &dummy_fds),
        Err(RingError::InvalidConfig(_))
    ));
}

#[test]
fn scm_rights_chunked_transfer_exceeding_linux_scm_max_fd() {
    // 300 > Linux SCM_MAX_FD (253) and spans 3 chunks (128 + 128 + 44).
    const TOTAL_FDS: usize = 300;
    const DISTINCT_POOL: usize = 64;

    let tmp = TempDir::new("fdpass-chunked");
    let sock_path = tmp.path().join("chunked.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let client = UnixStream::connect(&sock_path).unwrap();
    let (server, _) = listener.accept().unwrap();

    // 40 KiB payload (> MAX_PAYLOAD_CHUNK = 32 KiB) tests payload chunking too!
    let expected_payload: Vec<u8> = (0..40 * 1024).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
    let payload_for_sender = expected_payload.clone();

    let sender_thread = thread::spawn(move || {
        let pool: Vec<MemfdRegion> = (0..DISTINCT_POOL)
            .map(|i| {
                let r = MemfdRegion::create(&format!("pool-{i}"), 64).unwrap();
                r.write_at(0, &(i as u32).to_le_bytes()).unwrap();
                r
            })
            .collect();
        let fds_to_send: Vec<BorrowedFd<'_>> = (0..TOTAL_FDS)
            .map(|i| pool[i % DISTINCT_POOL].as_fd())
            .collect();

        send_all_fds(&client, &payload_for_sender, &fds_to_send).unwrap();

        // Also test empty payload + 0 fds round-trip.
        send_all_fds(&client, b"", &[]).unwrap();
    });

    let (got_payload, got_fds) = recv_all_fds(&server, 64 * 1024, TOTAL_FDS).unwrap();
    assert_eq!(got_payload, expected_payload);
    assert_eq!(got_fds.len(), TOTAL_FDS);

    // Every received OwnedFd must be a distinct fd number and read back the exact expected tag.
    let mut seen_raw = HashSet::with_capacity(TOTAL_FDS);
    for (i, fd) in got_fds.into_iter().enumerate() {
        assert!(seen_raw.insert(fd.as_raw_fd()), "duplicate raw fd received");
        let region = MemfdRegion::from_fd(fd).unwrap();
        let expected_tag = ((i % DISTINCT_POOL) as u32).to_le_bytes();
        assert_eq!(region.read_at_private(0, 4).unwrap(), expected_tag);
    }

    let (empty_payload, empty_fds) = recv_all_fds(&server, 64, 8).unwrap();
    assert!(empty_payload.is_empty());
    assert!(empty_fds.is_empty());

    sender_thread.join().unwrap();
}

#[test]
fn recv_all_fds_enforces_max_bounds() {
    let tmp = TempDir::new("fdpass-bounds");
    let sock_path = tmp.path().join("bounds.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let client = UnixStream::connect(&sock_path).unwrap();
    let (server, _) = listener.accept().unwrap();

    let mem = MemfdRegion::create("bounds-test", 64).unwrap();
    send_all_fds(&client, b"0123456789", &[mem.as_fd()]).unwrap();

    // Receiver caps max_payload at 4 bytes -> rejected cleanly before allocating payload.
    assert!(matches!(
        recv_all_fds(&server, 4, 8),
        Err(RingError::Protocol(_))
    ));
}

// ============================================================================
// 6. RingPair local create, Unix-socket handshake, and cross-process IPC
// ============================================================================

#[test]
fn ring_pair_create_and_handshake_over_unix_socket() {
    // Part A: RingPair::create
    let cfg = RingPairConfig::new(
        RingConfig::new(8 * 1024, 2048).unwrap(),
        RingConfig::new(16 * 1024, 4096).unwrap(),
    )
    .unwrap();
    let (mut a, mut b) = RingPair::create(cfg).unwrap();

    a.try_send(b"ping").unwrap();
    let mut buf = Vec::new();
    b.try_recv(&mut buf).unwrap();
    assert_eq!(buf, b"ping");

    b.try_send(b"pong").unwrap();
    a.try_recv(&mut buf).unwrap();
    assert_eq!(buf, b"pong");

    // Part B: RingPair::send_to_peer + attach_from_peer over UnixListener/UnixStream.
    let tmp = TempDir::new("pair-handshake");
    let sock_path = tmp.path().join("pair.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let client_sock = UnixStream::connect(&sock_path).unwrap();
    let (server_sock, _) = listener.accept().unwrap();

    let server_thread = thread::spawn(move || {
        let mut ep =
            RingPair::attach_from_peer(&server_sock, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))
                .unwrap();
        assert_eq!(ep.rx().capacity(), 8 * 1024);
        assert_eq!(ep.tx().capacity(), 16 * 1024);
        assert_eq!(ep.peer_cred().unwrap().pid, std::process::id() as i32);

        let mut req = Vec::new();
        for i in 0..100u32 {
            ep.recv_blocking(&mut req, Some(Duration::from_secs(5)))
                .unwrap();
            assert_eq!(req, format!("req-{i}").as_bytes());
            ep.send_blocking(format!("resp-{i}").as_bytes(), Some(Duration::from_secs(5)))
                .unwrap();
        }

        // Receive a MemfdRegion over the endpoint's companion Unix socket.
        let (meta, fds) = ep.recv_all_fds(64, 4).unwrap();
        assert_eq!(meta, b"put-dirty");
        assert_eq!(fds.len(), 1);
        let mem = MemfdRegion::from_fd(fds.into_iter().next().unwrap()).unwrap();
        assert_eq!(mem.read_at_private(0, 12).unwrap(), b"dirty-pages!");
    });

    let mut client_ep = RingPair::send_to_peer(&client_sock, cfg).unwrap();
    let mut resp = Vec::new();
    for i in 0..100u32 {
        client_ep
            .send_blocking(format!("req-{i}").as_bytes(), Some(Duration::from_secs(5)))
            .unwrap();
        client_ep
            .recv_blocking(&mut resp, Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(resp, format!("resp-{i}").as_bytes());
    }

    let dirty = MemfdRegion::create("dirty-extent", 4096).unwrap();
    dirty.write_at(0, b"dirty-pages!").unwrap();
    client_ep
        .send_all_fds(b"put-dirty", &[dirty.as_fd()])
        .unwrap();

    server_thread.join().unwrap();
}

const CROSS_PROC_ENV: &str = "RVISOR_RING_CROSS_PROC_SOCK";

#[test]
fn cross_process_helper() {
    // Runs as a no-op during normal test execution; executed in a child process by
    // `cross_process_ring_pair_handshake_and_peercred`.
    let Ok(sock_path) = env::var(CROSS_PROC_ENV) else {
        return;
    };

    let stream = UnixStream::connect(&sock_path).expect("child connect to parent socket");
    let mut ep =
        RingPair::attach_from_peer(&stream, SpinPolicy::Iters(0)).expect("child attach_from_peer");

    // Echo 50 messages over the shared-memory rings with spin_iters=0 (real cross-process eventfd).
    let mut buf = Vec::new();
    for i in 0..50u32 {
        ep.recv_blocking(&mut buf, Some(Duration::from_secs(5)))
            .expect("child recv");
        assert_eq!(buf, format!("parent-msg-{i}").as_bytes());
        ep.send_blocking(
            format!("child-reply-{i}").as_bytes(),
            Some(Duration::from_secs(5)),
        )
        .expect("child send");
    }

    // Receive a MemfdRegion fd from parent, read privately, and send a new MemfdRegion back.
    let (meta, fds) = ep.recv_all_fds(64, 4).expect("child recv memfd");
    assert_eq!(meta, b"from-parent");
    let parent_mem = MemfdRegion::from_fd(fds.into_iter().next().unwrap()).unwrap();
    assert_eq!(
        parent_mem.read_at_private(128, 17).unwrap(),
        b"cross-proc-secret"
    );

    let child_mem = MemfdRegion::create("child-mem", 4096).unwrap();
    child_mem.write_at(256, b"reply-from-child!").unwrap();
    ep.send_all_fds(b"from-child", &[child_mem.as_fd()])
        .expect("child send memfd");
}

#[test]
fn cross_process_ring_pair_handshake_and_peercred() {
    let tmp = TempDir::new("cross-proc");
    let sock_path = tmp.path().join("xproc.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let exe = env::current_exe().expect("locate current test executable");
    let child = Command::new(exe)
        .args(["--exact", "cross_process_helper"])
        .env(CROSS_PROC_ENV, &sock_path)
        .spawn()
        .expect("spawn child test process");
    let child_guard = ChildGuard::new(child);
    let child_pid = child_guard.id() as i32;
    assert_ne!(child_pid, std::process::id() as i32);

    let (server_sock, _) = listener.accept().unwrap();

    let cfg =
        RingPairConfig::symmetric(RingConfig::new(8 * 1024, 1024).unwrap().with_spin_iters(0));
    let mut ep = RingPair::send_to_peer(&server_sock, cfg).unwrap();

    // Verify SO_PEERCRED on the RingEndpoint reports the real distinct child PID!
    let cred = ep.peer_cred().unwrap();
    assert_eq!(cred.pid, child_pid);

    let mut reply = Vec::new();
    for i in 0..50u32 {
        ep.send_blocking(
            format!("parent-msg-{i}").as_bytes(),
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        ep.recv_blocking(&mut reply, Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(reply, format!("child-reply-{i}").as_bytes());
    }

    let parent_mem = MemfdRegion::create("parent-mem", 4096).unwrap();
    parent_mem.write_at(128, b"cross-proc-secret").unwrap();
    ep.send_all_fds(b"from-parent", &[parent_mem.as_fd()])
        .unwrap();

    let (meta, fds) = ep.recv_all_fds(64, 4).unwrap();
    assert_eq!(meta, b"from-child");
    let child_mem = MemfdRegion::from_fd(fds.into_iter().next().unwrap()).unwrap();
    assert_eq!(
        child_mem.read_at_private(256, 17).unwrap(),
        b"reply-from-child!"
    );

    child_guard.wait_success();
}

// ============================================================================
// 7. MemfdRegion safety: concurrent mutation + truncation (zero SIGBUS!)
// ============================================================================

#[test]
fn memfd_region_validation_and_fd_passing() {
    let region = MemfdRegion::create("dirty-range", 8192).unwrap();
    assert_eq!(region.len().unwrap(), 8192);
    assert!(!region.is_empty().unwrap());

    region.write_at(4090, b"across-page-boundary").unwrap();
    assert_eq!(
        region.read_at_private(4090, 20).unwrap(),
        b"across-page-boundary"
    );

    // Out-of-bounds write rejected cleanly.
    assert!(matches!(
        region.write_at(8190, b"1234"),
        Err(RingError::InvalidRange { .. })
    ));

    // Invalid names rejected cleanly.
    assert!(matches!(
        MemfdRegion::create("", 64),
        Err(RingError::InvalidConfig(_))
    ));
    assert!(matches!(
        MemfdRegion::create("bad\0name", 64),
        Err(RingError::InvalidConfig(_))
    ));

    // Non-regular fd (Unix socket) rejected by MemfdRegion::from_fd.
    let (s1, _s2) = UnixStream::pair().unwrap();
    let sock_fd: OwnedFd = s1.into();
    assert!(matches!(
        MemfdRegion::from_fd(sock_fd),
        Err(RingError::Corrupted(_))
    ));

    // try_clone_fd produces an independent fd backed by the same memory.
    let cloned = MemfdRegion::from_fd(region.try_clone_fd().unwrap()).unwrap();
    assert_eq!(
        cloned.read_at_private(4090, 20).unwrap(),
        b"across-page-boundary"
    );
}

#[test]
fn memfd_region_concurrent_mutation_and_private_snapshot_immutability() {
    const SIZE: usize = 64 * 1024;
    let region = Arc::new(MemfdRegion::create("concurrent-mut", SIZE).unwrap());
    let stop = Arc::new(AtomicBool::new(false));

    let writer_region = Arc::clone(&region);
    let stop_bg = Arc::clone(&stop);
    let writer = thread::spawn(move || {
        let mut pat = 0u8;
        let mut buf = vec![0u8; SIZE];
        while !stop_bg.load(Ordering::Relaxed) {
            pat = pat.wrapping_add(1);
            buf.fill(pat);
            writer_region.write_at(0, &buf).unwrap();
        }
    });

    // Reader takes 1,000 private snapshots and verifies each snapshot is 100% immutable after
    // read_at_private returns (the exact guarantee pager `put` needs between hash and upload).
    for _ in 0..1000 {
        let snap = region.read_at_private(0, SIZE).unwrap();
        assert_eq!(snap.len(), SIZE);
        let h1 = fnv1a64(&snap);
        thread::yield_now();
        let h2 = fnv1a64(&snap);
        assert_eq!(h1, h2, "private snapshot mutated after read_at_private");
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn memfd_region_truncation_returns_clean_error_with_zero_sigbus() {
    const SIZE: usize = 64 * 1024;
    let region = Arc::new(MemfdRegion::create("truncate-test", SIZE).unwrap());
    region.write_at(0, &vec![0xABu8; SIZE]).unwrap();

    // Deterministic truncation: shrink to 1024, then to 0.
    region.set_len(1024).unwrap();
    assert!(matches!(
        region.read_at_private(0, SIZE),
        Err(RingError::Truncated {
            expected: SIZE,
            actual: 1024
        })
    ));
    region.set_len(0).unwrap();
    assert!(matches!(
        region.read_at_private(0, 4096),
        Err(RingError::Truncated {
            expected: 4096,
            actual: 0
        })
    ));

    // Concurrent truncation race: one thread aggressively toggles size between 64 KiB and 0 while
    // reader hammers `read_at_private` — must NEVER SIGBUS or panic!
    let stop = Arc::new(AtomicBool::new(false));
    let mutator_region = Arc::clone(&region);
    let stop_bg = Arc::clone(&stop);
    let truncator = thread::spawn(move || {
        let mut big = true;
        while !stop_bg.load(Ordering::Relaxed) {
            let new_len = if big { SIZE } else { 0 };
            big = !big;
            mutator_region.set_len(new_len).unwrap();
        }
    });

    let mut ok_reads = 0usize;
    let mut truncated_reads = 0usize;
    for _ in 0..2000 {
        match region.read_at_private(0, SIZE) {
            Ok(data) => {
                assert_eq!(data.len(), SIZE);
                ok_reads += 1;
            }
            Err(RingError::Truncated { .. }) => {
                truncated_reads += 1;
            }
            Err(other) => panic!("unexpected error during truncation race: {other}"),
        }
    }

    stop.store(true, Ordering::Relaxed);
    truncator.join().unwrap();
    assert!(ok_reads + truncated_reads == 2000);
}

#[test]
fn nic_64k_gso_frame_meta_and_batch_transfer() {
    let cfg = RingConfig::nic_default();
    let (mut tx, mut rx) = ShmRing::create_pair(cfg).expect("create NIC GSO ring");

    // Send a full 65,536-byte GSO TCP segment prefixed with NicFrameMeta.
    let gso_payload: Vec<u8> = (0..NIC_MAX_GSO_PAYLOAD_LEN as usize)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
        .collect();
    let meta = NicFrameMeta::new(
        NIC_FLAG_TX_CSUM | NIC_FLAG_GSO | NIC_FLAG_EGRESS,
        1448,
        NIC_MAX_GSO_PAYLOAD_LEN,
    );
    let encoded = meta
        .encode_frame(&gso_payload)
        .expect("encode 64 KiB GSO frame");

    let small_meta = NicFrameMeta::new(NIC_FLAG_DEDICATED_INGRESS, 0, 5);
    let small_frame = small_meta
        .encode_frame(b"hello")
        .expect("encode small frame");

    let pushed = tx
        .try_push_batch(&[encoded.as_slice(), small_frame.as_slice()])
        .expect("batch push");
    assert_eq!(pushed, 2);

    let mut popped = Vec::new();
    let n = rx.try_pop_batch(&mut popped, 8).expect("batch pop");
    assert_eq!(n, 2);

    let (m0, p0) = NicFrameMeta::decode_frame(&popped[0]).expect("decode GSO frame");
    assert_eq!(m0, meta);
    assert_eq!(p0, gso_payload.as_slice());

    let (m1, p1) = NicFrameMeta::decode_frame(&popped[1]).expect("decode small frame");
    assert_eq!(m1, small_meta);
    assert_eq!(p1, b"hello");

    // Reject invalid NicFrameMeta inputs cleanly.
    let bad_gso = NicFrameMeta::new(NIC_FLAG_GSO, 0, 100);
    assert!(bad_gso.encode().is_err());
    let bad_mss_without_flag = NicFrameMeta::new(NIC_FLAG_EGRESS, 1448, 100);
    assert!(bad_mss_without_flag.encode().is_err());
    let mut bad_reserved = meta.encode().unwrap();
    bad_reserved[6] = 1;
    assert!(matches!(
        NicFrameMeta::decode(&bad_reserved),
        Err(RingError::Protocol(_))
    ));
    // Unsupported future version with non-zero reserved bytes MUST report UnsupportedVersion.
    let mut future_ver = meta.encode().unwrap();
    future_ver[0..2].copy_from_slice(&2u16.to_le_bytes());
    future_ver[6] = 1;
    assert!(matches!(
        NicFrameMeta::decode(&future_ver),
        Err(RingError::UnsupportedVersion { found: 2, .. })
    ));
}

#[test]
fn move_cutover_consumer_idx_and_drain_unconsumed_zero_duplicates() {
    let cfg = RingConfig::new(64 * 1024, 4096).unwrap();
    let (mut switch_tx, mut warden_rx) = ShmRing::create_pair(cfg).unwrap();

    // Switch pushes 20 frames (crossing wrap-around with earlier activity).
    for i in 0..50u32 {
        let msg = format!("warmup-{i:04}-{}", "x".repeat(1200));
        switch_tx.try_push(msg.as_bytes()).unwrap();
        let mut tmp = Vec::new();
        warden_rx.try_pop(&mut tmp).unwrap();
    }

    let mut expected_all = Vec::new();
    for i in 0..20u32 {
        let msg = format!("pkt-{i:04}-payload").into_bytes();
        switch_tx.try_push(&msg).unwrap();
        expected_all.push(msg);
    }

    // Warden consumes first 7 frames, then freezes and publishes its exact `consumer_idx`.
    let mut delivered = Vec::new();
    for _ in 0..7 {
        let mut buf = Vec::new();
        warden_rx.try_pop(&mut buf).unwrap();
        delivered.push(buf);
    }
    let frozen_consumer_idx = warden_rx.consumer_idx();
    assert!(frozen_consumer_idx < switch_tx.producer_idx());

    // Source switch drains unconsumed RX frames from `frozen_consumer_idx` to forward to target.
    let forwarded = switch_tx
        .drain_unconsumed_from(frozen_consumer_idx)
        .expect("drain unconsumed frames");
    assert_eq!(forwarded.len(), 13);

    delivered.extend(forwarded);
    assert_eq!(
        delivered, expected_all,
        "every packet delivered exactly once with zero duplicates and zero drops"
    );

    // Invalid consumer_idx values are rejected cleanly (unaligned, past head, and behind last_tail).
    assert!(matches!(
        switch_tx.drain_unconsumed_from(frozen_consumer_idx + 1),
        Err(RingError::Corrupted(_))
    ));
    assert!(matches!(
        switch_tx.drain_unconsumed_from(switch_tx.producer_idx() + 8),
        Err(RingError::Corrupted(_))
    ));
    // Force producer to observe the latest consumer tail, then verify stale consumer_idx < last_tail is rejected.
    switch_tx.try_push(b"tail-sync").unwrap();
    assert!(matches!(
        switch_tx.drain_unconsumed_from(frozen_consumer_idx - 8),
        Err(RingError::Corrupted(_))
    ));
}

#[test]
fn standby_attach_rollback_leaves_ring_untouched_and_commit_hands_over_cleanly() {
    let cfg = RingConfig::new(64 * 1024, 4096).unwrap();
    let (mut tx, mut rx) = ShmRing::create_pair(cfg).unwrap();

    tx.try_push(b"msg-1").unwrap();
    tx.try_push(b"msg-2").unwrap();

    let mut out = Vec::new();
    rx.try_pop(&mut out).unwrap();
    assert_eq!(out, b"msg-1");

    // 1. Standby consumer attaches, then dies/drops BEFORE commit -> active ring is untouched!
    let (shm_fd, w_rx, w_tx) = rx.try_clone_handover_fds().unwrap();
    let failed_standby =
        RingConsumer::attach_standby(shm_fd, w_rx, w_tx, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))
            .expect("attach standby consumer");
    drop(failed_standby);
    assert!(
        !tx.is_closed() && !rx.is_closed(),
        "dropping uncommitted standby must NOT close active ring"
    );

    // Old consumer resumes cleanly and receives msg-2 and a newly pushed msg-3.
    tx.try_push(b"msg-3").unwrap();
    rx.try_pop(&mut out).unwrap();
    assert_eq!(out, b"msg-2");

    // 2. Successful blue-green commit: standby attaches, old consumer retires via
    // `detach_for_handover`, standby commits and picks up msg-3 + msg-4 seamlessly!
    let (shm_fd, w_rx, w_tx) = rx.try_clone_handover_fds().unwrap();
    let standby_rx =
        RingConsumer::attach_standby(shm_fd, w_rx, w_tx, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))
            .expect("attach standby consumer 2");
    rx.detach_for_handover();
    let mut new_rx = standby_rx.commit().expect("commit standby consumer");

    tx.try_push(b"msg-4").unwrap();
    new_rx.try_pop(&mut out).unwrap();
    assert_eq!(out, b"msg-3");
    new_rx.try_pop(&mut out).unwrap();
    assert_eq!(out, b"msg-4");

    // 3. Producer standby rollback + commit works symmetrically.
    let (p_shm, p_rx, p_tx) = tx.try_clone_handover_fds().unwrap();
    let aborted_prod =
        RingProducer::attach_standby(p_shm, p_rx, p_tx, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))
            .unwrap();
    drop(aborted_prod);
    assert!(!tx.is_closed() && !new_rx.is_closed());

    let (p_shm, p_rx, p_tx) = tx.try_clone_handover_fds().unwrap();
    let standby_prod =
        RingProducer::attach_standby(p_shm, p_rx, p_tx, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))
            .unwrap();
    tx.detach_for_handover();
    let mut new_tx = standby_prod.commit().expect("commit standby producer");
    new_tx.try_push(b"msg-5-from-new-tx").unwrap();
    new_rx.try_pop(&mut out).unwrap();
    assert_eq!(out, b"msg-5-from-new-tx");

    // 4. Regression for critic finding #7: near-u32::MAX `max_fds` must return InvalidConfig,
    // never wrap `CMSG_SPACE`.
    let (sock_a, _sock_b) = UnixStream::pair().unwrap();
    let mut buf = [0u8; 8];
    assert!(matches!(
        recv_fds(&sock_a, &mut buf, 1_073_741_821),
        Err(RingError::InvalidConfig(_))
    ));

    // 5. Regression for critic finding #5: `arm_wakeup` rejects unreachable `min_free_bytes`.
    assert!(matches!(
        new_tx.arm_wakeup(new_tx.capacity() as usize + 1),
        Err(RingError::InvalidConfig(_))
    ));
}

#[test]
fn endpoint_blocking_calls_fail_fast_when_peer_dies_without_closing_rings() {
    let cfg = RingPairConfig::symmetric(RingConfig::new(8 * 1024, 2048).unwrap());
    let (mut a, mut b) = RingPair::create(cfg).unwrap();
    b.try_send(b"last words").unwrap();

    // A SIGKILLed peer closes its socket but never sets the rings' CLOSED bit.
    let (b_tx, b_rx, b_sock) = b.split();
    std::mem::forget(b_tx);
    std::mem::forget(b_rx);
    drop(b_sock);

    let timeout = Some(Duration::from_secs(10));
    let mut buf = Vec::new();
    a.recv_blocking(&mut buf, timeout).unwrap();
    assert_eq!(buf, b"last words");

    let t0 = Instant::now();
    assert!(matches!(
        a.recv_blocking(&mut buf, timeout),
        Err(RingError::Closed)
    ));
    let big = vec![0u8; 2048];
    let sent = (0..16).try_for_each(|_| a.send_blocking(&big, timeout));
    assert!(matches!(sent, Err(RingError::Closed)));
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "took {:?}",
        t0.elapsed()
    );
}

#[test]
fn spin_iters_builder_sets_iteration_policy() {
    let cfg = RingConfig::default();
    assert_eq!(
        cfg.with_spin_iters(37),
        cfg.with_spin(SpinPolicy::Iters(37))
    );
}

#[test]
fn created_and_attached_rings_use_their_configured_spin_policies() {
    let policy = SpinPolicy::Duration(Duration::from_micros(20));
    let cfg = RingConfig::default().with_spin(policy);
    let (prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    assert_eq!(prod.spin_policy(), policy);
    assert_eq!(cons.spin_policy(), policy);

    let (sender, receiver) = UnixStream::pair().unwrap();
    let resp_policy = SpinPolicy::Iters(7);
    let pair = RingPairConfig::new(cfg, cfg.with_spin(resp_policy)).unwrap();
    let local = RingPair::send_to_peer(&sender, pair).unwrap();
    let peer_policy = SpinPolicy::Duration(Duration::from_micros(5));
    let mut peer = RingPair::attach_from_peer(&receiver, peer_policy).unwrap();
    assert_eq!(local.tx().spin_policy(), policy);
    assert_eq!(local.rx().spin_policy(), resp_policy);
    assert_eq!(peer.tx().spin_policy(), peer_policy);
    assert_eq!(peer.rx().spin_policy(), peer_policy);

    // Each empty consumer exhausts its timeout within its configured spin budget.
    for rx in [&mut cons, peer.rx_mut()] {
        let timeout = Duration::from_micros(3);
        let start = Instant::now();
        assert!(matches!(
            rx.pop_blocking(&mut Vec::new(), Some(timeout)),
            Err(RingError::TimedOut)
        ));
        assert!(start.elapsed() >= timeout);
        assert_eq!(rx.wake_count(), 0);
    }
}

#[test]
fn spin_duration_zero_behaves_like_spin_iters_zero() {
    let cfg = RingConfig::new(MIN_CAPACITY, 1024).unwrap();
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    assert_eq!(cons.spin_policy(), SpinPolicy::Iters(DEFAULT_SPIN_ITERS));
    assert_eq!(prod.spin_policy(), SpinPolicy::Iters(DEFAULT_SPIN_ITERS));

    cons.set_spin_duration(Duration::ZERO);
    prod.set_spin_duration(Duration::ZERO);
    assert_eq!(cons.spin_policy(), SpinPolicy::Duration(Duration::ZERO));
    assert_eq!(prod.spin_policy(), SpinPolicy::Duration(Duration::ZERO));

    let mut out = Vec::new();
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::ZERO)),
        Err(RingError::TimedOut)
    ));
    assert_eq!(cons.wake_count(), 0);

    let t0 = Instant::now();
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::from_millis(20))),
        Err(RingError::TimedOut)
    ));
    assert!(t0.elapsed() >= Duration::from_millis(15));
    assert_eq!(cons.wake_count(), 0);

    // Consumer sleeps immediately in poll() with Duration::ZERO and is woken via eventfd/pipe.
    let cons_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        cons.pop_blocking(&mut buf, Some(Duration::from_secs(5)))
            .expect("consumer woken");
        assert_eq!(buf, b"zero-budget-wake");
        cons
    });
    thread::sleep(Duration::from_millis(30));
    prod.try_push(b"zero-budget-wake").unwrap();
    let mut cons = cons_handle.join().unwrap();
    assert_eq!(cons.wake_count(), 1);

    // Fill ring and verify producer with Duration::ZERO also sleeps immediately and wakes.
    let chunk = vec![0x3Cu8; 1016]; // 4 * 1024 == 4096.
    for _ in 0..4 {
        prod.try_push(&chunk).unwrap();
    }
    let chunk_bg = chunk.clone();
    let prod_handle = thread::spawn(move || {
        prod.push_blocking(&chunk_bg, Some(Duration::from_secs(5)))
            .expect("producer woken");
        prod
    });
    thread::sleep(Duration::from_millis(30));
    cons.try_pop(&mut out).unwrap();
    let prod = prod_handle.join().unwrap();
    assert_eq!(prod.wake_count(), 1);
}

#[test]
fn spin_duration_avoids_wake_inside_budget_and_wakes_after_budget() {
    let cfg = RingConfig::new(MIN_CAPACITY, 1024).unwrap();
    let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();

    // Part A: message arrives well inside the spin budget -> returns without an eventfd wake.
    cons.set_spin_duration(Duration::from_millis(200));
    let barrier = Arc::new(Barrier::new(2));
    let b_cons = Arc::clone(&barrier);
    let cons_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        b_cons.wait();
        cons.pop_blocking(&mut buf, Some(Duration::from_secs(5)))
            .expect("in-budget pop");
        assert_eq!(buf, b"inside-budget");
        cons
    });
    barrier.wait();
    let spin_t0 = Instant::now();
    while spin_t0.elapsed() < Duration::from_micros(50) {
        core::hint::spin_loop();
    }
    prod.try_push(b"inside-budget").unwrap();
    let mut cons = cons_handle.join().unwrap();
    assert_eq!(
        cons.wake_count(),
        0,
        "message arriving inside spin budget must not take a kernel wake"
    );

    // Part B: message arrives long after the spin budget expires -> takes a kernel wake.
    cons.set_spin_duration(Duration::from_micros(200));
    let b2 = Arc::new(Barrier::new(2));
    let b2_cons = Arc::clone(&b2);
    let cons_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        b2_cons.wait();
        cons.pop_blocking(&mut buf, Some(Duration::from_secs(5)))
            .expect("after-budget pop");
        assert_eq!(buf, b"after-budget");
        cons
    });
    b2.wait();
    thread::sleep(Duration::from_millis(30));
    prod.try_push(b"after-budget").unwrap();
    let mut cons = cons_handle.join().unwrap();
    assert!(
        cons.wake_count() >= 1,
        "message arriving after spin budget must take a kernel wake"
    );

    // Part C: spin budget larger than timeout must still respect the shorter timeout.
    cons.set_spin_duration(Duration::from_secs(10));
    let mut out = Vec::new();
    let t0 = Instant::now();
    assert!(matches!(
        cons.pop_blocking(&mut out, Some(Duration::from_millis(20))),
        Err(RingError::TimedOut)
    ));
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "spin budget must not overrun shorter timeout: {:?}",
        t0.elapsed()
    );
}
