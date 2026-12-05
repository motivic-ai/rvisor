use super::*;
use rvisor_kernel_net::abi::{AF_INET, IPPROTO_TCP};
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_ring::RingError;

#[test]
fn net_nic_driver_retains_tx_frames_in_fifo_order_across_backpressure() {
    let net = NetSubsystem::new_default(NetJobId::new(1, 42));
    let stack = net.stack();
    let sock = stack.tcp_socket(AF_INET).expect("tcp_socket");
    let _ = stack.tcp_connect(
        sock,
        NetSocketAddr::new(IpAddrBytes::v4(198, 51, 100, 10), 80),
        1_000_000,
    );
    // Second SYN-producing connection so at least 2 frames are queued.
    let sock2 = stack.tcp_socket(AF_INET).expect("tcp_socket 2");
    let _ = stack.tcp_connect(
        sock2,
        NetSocketAddr::new(IpAddrBytes::v4(198, 51, 100, 11), 81),
        1_000_001,
    );
    let _ = (IPPROTO_TCP, TcpConfig::default());

    let driver = NetNicDriver {
        net: RwLock::new(Some(Arc::clone(&net))),
        closed: AtomicBool::new(false),
        pending_tx: Mutex::new(VecDeque::new()),
    };

    // First drain accepts 1 frame and simulates ring backpressure (`RingError::Full`) on the 2nd.
    let mut first_batch = Vec::new();
    let n1 = driver.drain_tx_batch(&mut |meta, bytes| {
        if first_batch.is_empty() {
            first_batch.push((meta.payload_len, bytes.to_vec()));
            Ok(())
        } else {
            Err(ShmNicError::Ring(RingError::Full))
        }
    });
    assert_eq!(n1, 1);
    assert_eq!(first_batch.len(), 1);

    // Queue a 3rd frame while the ring is still backpressured; repeated drains while full
    // must NOT pull the 3rd frame out of `tx_queue` into `pending_tx` (preserving the
    // `TX_QUEUE_MAX_FRAMES` bound).
    let sock3 = stack.tcp_socket(AF_INET).expect("tcp_socket 3");
    let _ = stack.tcp_connect(
        sock3,
        NetSocketAddr::new(IpAddrBytes::v4(198, 51, 100, 12), 82),
        1_000_002,
    );
    let n_stalled = driver.drain_tx_batch(&mut |_, _| Err(ShmNicError::Ring(RingError::Full)));
    assert_eq!(n_stalled, 0);
    assert_eq!(
        driver.pending_tx.lock().unwrap().len(),
        1,
        "stalled drain must not pull additional frames from tx_queue into pending_tx"
    );

    // Once the ring accepts frames again, drain emits the retained 2nd frame followed by the
    // 3rd frame in strict FIFO order.
    let mut second_batch = Vec::new();
    let n2 = driver.drain_tx_batch(&mut |meta, bytes| {
        second_batch.push((meta.payload_len, bytes.to_vec()));
        Ok(())
    });
    assert_eq!(n2, 2);
    assert_eq!(second_batch.len(), 2);
    assert_ne!(first_batch[0].1, second_batch[0].1);
    assert_ne!(second_batch[0].1, second_batch[1].1);

    // Process empty and small RX batches cleanly without panicking.
    driver.process_rx_batch(&[]);
    let dummy = [0u8; 20];
    let meta = NicFrameMeta::new(0, 0, dummy.len() as u32);
    let small = [(meta, &dummy[..]); 4];
    driver.process_rx_batch(&small);
    let large = vec![(meta, &dummy[..]); 70];
    driver.process_rx_batch(&large);
}
