use super::*;

#[test]
fn frame_header_requires_v2_and_supports_64k_gso() {
    assert!(!is_supported_nic_version(0));
    assert!(!is_supported_nic_version(1));
    assert!(is_supported_nic_version(NIC_PROTOCOL_VERSION));
    assert!(!is_supported_nic_version(3));

    let payload = vec![0xABu8; 65_536];
    let mut frame = NicFrame::new_gso_tcp(payload.clone(), 1460, true);
    frame.header.seq = 42;
    let wire = frame.encode().unwrap();
    let decoded = NicFrame::decode(&wire).unwrap();
    assert_eq!(decoded.header.version, NIC_PROTOCOL_VERSION);
    assert_eq!(decoded.header.gso_mss, 1460);
    assert_eq!(decoded.header.seq, 42);
    assert!(decoded.header.flags.contains(NicFrameFlags::GSO_TCP_V6));
    assert_eq!(decoded.payload.len(), 65_536);

    // Non-v2 versions (including v1) must be rejected on both encode and decode.
    for bad_ver in [0u16, 1, 3] {
        let mut bad = frame.clone();
        bad.header.version = bad_ver;
        assert!(matches!(
            bad.encode(),
            Err(NicError::UnsupportedVersion(v)) if v == bad_ver
        ));
        let mut bad_wire = wire.clone();
        bad_wire[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        assert!(matches!(
            NicFrame::decode(&bad_wire),
            Err(NicError::UnsupportedVersion(v)) if v == bad_ver
        ));
    }
}

#[test]
fn consumer_index_drain_prevents_double_delivery() {
    let (switch_port, warden) = InMemoryNicPort::pair(64);
    let frames: Vec<NicFrame> = (0u8..10).map(|i| NicFrame::new_ip(vec![i; 64])).collect();
    assert_eq!(switch_port.rx_enqueue_batch(&frames), 10);
    assert_eq!(switch_port.rx_producer_idx(), 10);

    // Warden peeks 6 frames, processes 4, publishes consumer_idx = 4, and freezes.
    let mut peeked = Vec::new();
    assert_eq!(warden.rx_peek_batch(0, &mut peeked, 6), 6);
    assert_eq!(peeked[0].header.seq, 0);
    assert_eq!(peeked[5].header.seq, 5);

    warden.publish_rx_consumer_idx(4);
    assert_eq!(switch_port.rx_consumer_idx(), 4);

    // Switch drains from published consumer_idx = 4 -> must get exact frames 4..10.
    let drained = switch_port.drain_rx_from(switch_port.rx_consumer_idx());
    let seqs: Vec<u64> = drained.iter().map(|f| f.header.seq).collect();
    assert_eq!(seqs, vec![4, 5, 6, 7, 8, 9]);
    assert!(switch_port.drain_rx_from(4).is_empty());
}

#[test]
fn unix_socket_nic_transport_requires_v2_and_transfers_frames() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-nic-test-unix-")
        .tempdir()
        .unwrap();
    let sock_path = dir.path().join("nic.sock");

    let listener = UnixNicListener::bind(&sock_path).unwrap();

    // v1-only peer must be rejected with VersionMismatch.
    let sock_path_v1 = sock_path.clone();
    let v1_client = std::thread::spawn(move || {
        let mut client_hello = NicHello::local_default();
        client_hello.min_version = 1;
        client_hello.max_version = 1;
        UnixNicConnection::connect_with_hello(&sock_path_v1, client_hello)
    });
    assert!(matches!(
        listener.accept(),
        Err(NicError::VersionMismatch {
            local: (2, 2),
            peer: (1, 1)
        })
    ));
    assert!(matches!(
        v1_client.join().unwrap(),
        Err(NicError::VersionMismatch {
            local: (1, 1),
            peer: (2, 2)
        })
    ));

    // v2 peer succeeds and exchanges frames + consumer-index updates.
    let sock_path_clone = sock_path.clone();
    let client_handle = std::thread::spawn(move || {
        let mut conn = UnixNicConnection::connect(&sock_path_clone).unwrap();
        assert_eq!(conn.negotiated_version(), NIC_PROTOCOL_VERSION);
        conn.send_frame(&NicFrame::new_ip(b"from-warden".to_vec()))
            .unwrap();
        let reply = conn.recv_frame().unwrap();
        assert_eq!(reply.payload, b"from-switch");
        conn.send_consumer_idx_update(reply.header.seq + 1).unwrap();
    });

    let server_conn = listener.accept().unwrap();
    assert_eq!(server_conn.negotiated_version(), NIC_PROTOCOL_VERSION);
    let port = server_conn.into_nic_port(64).unwrap();

    let mut tx = Vec::new();
    for _ in 0..50 {
        if port.tx_dequeue_batch(&mut tx, 8) > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].payload, b"from-warden");

    port.rx_enqueue(NicFrame::new_ip(b"from-switch".to_vec()))
        .unwrap();
    client_handle.join().unwrap();

    for _ in 0..50 {
        if port.rx_consumer_idx() == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(port.rx_consumer_idx(), 1);
}
