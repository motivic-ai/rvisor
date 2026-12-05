//! Unit tests for deterministic chaos primitives: `ChaosRng`, `SkewedClock`,
//! `FaultInjectingDataLog`, and `ChaosNetworkProxy`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{RAFT_FRAME_HEADER_LEN, RAFT_FRAME_MAGIC, RAFT_WIRE_VERSION};

use crate::error::DataError;
use crate::log::{DataLog, LocalWalDataLog};
use crate::util::{Clock, ManualClock};

use super::clock::SkewedClock;
use super::faults::{ChaosFaultConfig, FaultController};
use super::log::FaultInjectingDataLog;
use super::network::ChaosNetworkProxy;
use super::rng::ChaosRng;

fn encode_test_rvrf_frame(msg_type: u16, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(RAFT_FRAME_HEADER_LEN + payload.len());
    buf.extend_from_slice(&RAFT_FRAME_MAGIC);
    buf.extend_from_slice(&RAFT_WIRE_VERSION.to_le_bytes());
    buf.extend_from_slice(&msg_type.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

fn read_test_rvrf_frame(stream: &mut TcpStream) -> Option<(u16, Vec<u8>)> {
    let mut header = [0u8; RAFT_FRAME_HEADER_LEN];
    stream.read_exact(&mut header).ok()?;
    assert_eq!(&header[0..4], &RAFT_FRAME_MAGIC);
    let msg_type = u16::from_le_bytes([header[6], header[7]]);
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).ok()?;
    Some((msg_type, payload))
}

#[test]
fn chaos_rng_is_deterministic_and_forks_independently() {
    let mut r1 = ChaosRng::new(42);
    let mut r2 = ChaosRng::new(42);
    let seq1: Vec<u64> = (0..64).map(|_| r1.next_u64()).collect();
    let seq2: Vec<u64> = (0..64).map(|_| r2.next_u64()).collect();
    assert_eq!(seq1, seq2);

    let mut r3 = ChaosRng::new(43);
    let seq3: Vec<u64> = (0..64).map(|_| r3.next_u64()).collect();
    assert_ne!(seq1, seq3);

    // Forking produces stable, label-isolated streams without mutating parent state.
    let mut f_net_a = ChaosRng::new(42).fork("net");
    let mut f_net_b = ChaosRng::new(42).fork("net");
    let mut f_disk = ChaosRng::new(42).fork("disk");
    assert_eq!(f_net_a.next_u64(), f_net_b.next_u64());
    assert_ne!(f_net_a.next_u64(), f_disk.next_u64());

    // Range and shuffle helpers stay in bounds and deterministic.
    for _ in 0..200 {
        let v = r1.gen_range(7);
        assert!(v < 7);
        let s = r1.gen_i64_range(-500, 500);
        assert!((-500..=500).contains(&s));
    }
    let mut a = [1, 2, 3, 4, 5, 6, 7, 8];
    let mut b = [1, 2, 3, 4, 5, 6, 7, 8];
    ChaosRng::new(99).shuffle(&mut a);
    ChaosRng::new(99).shuffle(&mut b);
    assert_eq!(a, b);
    assert!(!r1.chance(0, 10));
    assert!(r1.chance(10, 10));
}

#[test]
fn skewed_clock_applies_positive_negative_and_saturates_at_zero() {
    let base = Arc::new(ManualClock::new(1_000));
    let clock = SkewedClock::new(Arc::clone(&base) as Arc<dyn Clock>, 250);
    assert_eq!(clock.skew_ms(), 250);
    assert_eq!(clock.now_unix_ms(), 1_250);

    clock.set_skew_ms(-400);
    assert_eq!(clock.now_unix_ms(), 600);

    // Large negative skew must saturate at 0 rather than underflow.
    clock.set_skew_ms(-5_000);
    assert_eq!(clock.now_unix_ms(), 0);

    // Seeded random skew stays within bounds and is deterministic.
    let mut rng_a = ChaosRng::new(7);
    let mut rng_b = ChaosRng::new(7);
    let skew_a = clock.apply_random_skew(&mut rng_a, 500);
    let skew_b = clock.apply_random_skew(&mut rng_b, 500);
    assert_eq!(skew_a, skew_b);
    assert!((-500..=500).contains(&skew_a));
    assert_eq!(clock.skew_ms(), skew_a);
}

#[test]
fn fault_injecting_data_log_enospc_and_fsync_error_semantics() {
    let inner = Arc::new(LocalWalDataLog::in_memory());
    let faults = Arc::new(FaultController::new(11, ChaosFaultConfig::none()));
    let log = FaultInjectingDataLog::new(Arc::clone(&inner), 1, Arc::clone(&faults));

    // Normal write passes through cleanly.
    let idx1 = log.append(b"entry-1").expect("normal append");
    assert_eq!(idx1, 1);
    assert_eq!(inner.last_index(), 1);

    // Armed pre-write ENOSPC refuses BEFORE calling inner log -> inner last_index unchanged.
    log.arm_next_enospc();
    let err = log.append(b"entry-refused").unwrap_err();
    assert!(matches!(err, DataError::Io(_)), "expected Io, got {err:?}");
    assert_eq!(inner.last_index(), 1);
    assert_eq!(faults.disk_enospc_injected(), 1);

    // Armed post-write fsync error appends to inner log AND returns ambiguous Timeout!
    log.arm_next_fsync_error();
    let err = log.append(b"entry-ambiguous").unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)),
        "expected Timeout, got {err:?}"
    );
    assert_eq!(
        inner.last_index(),
        2,
        "entry must have been appended to inner log before fsync error"
    );
    assert_eq!(faults.disk_fsync_errors_injected(), 1);

    // Disabling faults bypasses any armed error.
    log.arm_next_enospc();
    faults.disable_all();
    let idx3 = log.append(b"entry-3").expect("append after disable_all");
    assert_eq!(idx3, 3);
}

#[test]
fn chaos_network_proxy_asymmetric_partition_drop_and_reorder() {
    // Bind two dummy backend "Raft nodes" (1 and 2).
    let l1 = TcpListener::bind("127.0.0.1:0").expect("bind node 1");
    let l2 = TcpListener::bind("127.0.0.1:0").expect("bind node 2");
    let addr1 = l1.local_addr().expect("addr1");
    let addr2 = l2.local_addr().expect("addr2");

    // 1. Test asymmetric partition: 1 -> 2 blocked while 2 -> 1 delivers freely!
    let faults = Arc::new(FaultController::new(123, ChaosFaultConfig::none()));
    faults.add_asymmetric_partition(1, 2);
    let mut proxy = ChaosNetworkProxy::start(&[(1, addr1), (2, addr2)], Arc::clone(&faults))
        .expect("start proxy");

    let recv1 = thread::spawn(move || {
        let (mut s, _) = l1.accept().expect("node 1 accept");
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        read_test_rvrf_frame(&mut s)
    });

    // Send on 2 -> 1 (open) and 1 -> 2 (partitioned).
    let mut s_2_to_1 = TcpStream::connect(proxy.proxy_addr(2, 1).unwrap()).expect("connect 2->1");
    s_2_to_1
        .write_all(&encode_test_rvrf_frame(1, b"from-2-to-1"))
        .expect("write 2->1");
    drop(s_2_to_1);

    let mut s_1_to_2 = TcpStream::connect(proxy.proxy_addr(1, 2).unwrap()).expect("connect 1->2");
    s_1_to_2
        .write_all(&encode_test_rvrf_frame(2, b"blocked-1-to-2"))
        .expect("write 1->2");
    drop(s_1_to_2);

    let got_on_1 = recv1.join().expect("join recv1");
    assert_eq!(got_on_1, Some((1, b"from-2-to-1".to_vec())));

    // Node 2 must not have received the blocked frame from 1.
    l2.set_nonblocking(true).expect("nonblocking l2");
    let deadline = Instant::now() + Duration::from_secs(2);
    while faults.packets_dropped() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(faults.packets_dropped() >= 1);
    assert!(
        l2.accept().is_err(),
        "1 -> 2 is asymmetrically partitioned so node 2 must not receive connection/frame"
    );
    proxy.shutdown();

    // 2. Test deterministic packet reorder (100% reorder chance) + idle flush!
    let l_a = TcpListener::bind("127.0.0.1:0").expect("bind A");
    let l_b = TcpListener::bind("127.0.0.1:0").expect("bind B");
    let addr_a = l_a.local_addr().unwrap();
    let addr_b = l_b.local_addr().unwrap();

    let mut reorder_cfg = ChaosFaultConfig::none();
    reorder_cfg.packet_reorder_chance = (1, 1);
    let reorder_faults = Arc::new(FaultController::new(55, reorder_cfg));
    let mut reorder_proxy =
        ChaosNetworkProxy::start(&[(1, addr_a), (2, addr_b)], Arc::clone(&reorder_faults))
            .expect("start reorder proxy");

    let recv_b = thread::spawn(move || {
        let (mut s, _) = l_b.accept().expect("B accept");
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let f1 = read_test_rvrf_frame(&mut s).expect("first delivered");
        let f2 = read_test_rvrf_frame(&mut s).expect("second delivered");
        (f1, f2)
    });

    let mut sender = TcpStream::connect(reorder_proxy.proxy_addr(1, 2).unwrap()).expect("connect");
    sender
        .write_all(&encode_test_rvrf_frame(1, b"first"))
        .expect("write first");
    sender
        .write_all(&encode_test_rvrf_frame(2, b"second"))
        .expect("write second");
    drop(sender);

    let (got1, got2) = recv_b.join().expect("join recv_b");
    assert_eq!(got1, (2, b"second".to_vec()));
    assert_eq!(got2, (1, b"first".to_vec()));
    assert!(reorder_faults.packets_reordered() >= 1);
    reorder_proxy.shutdown();

    // 3. Test deterministic packet drop (100% drop chance).
    let l_c = TcpListener::bind("127.0.0.1:0").expect("bind C");
    let l_d = TcpListener::bind("127.0.0.1:0").expect("bind D");
    let mut drop_cfg = ChaosFaultConfig::none();
    drop_cfg.packet_drop_chance = (1, 1);
    let drop_faults = Arc::new(FaultController::new(77, drop_cfg));
    let mut drop_proxy = ChaosNetworkProxy::start(
        &[
            (1, l_c.local_addr().unwrap()),
            (2, l_d.local_addr().unwrap()),
        ],
        Arc::clone(&drop_faults),
    )
    .expect("start drop proxy");

    let mut sender = TcpStream::connect(drop_proxy.proxy_addr(1, 2).unwrap()).expect("connect");
    sender
        .write_all(&encode_test_rvrf_frame(9, b"dropped"))
        .expect("write dropped");
    drop(sender);
    let deadline = Instant::now() + Duration::from_secs(2);
    while drop_faults.packets_dropped() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(drop_faults.packets_dropped() >= 1);
    drop_proxy.shutdown();
}
