use super::*;
use rvisor_protocol::LeaderTerm;

#[test]
fn transport_cleans_active_streams_and_reaps_readers_on_reconnect_and_unregister() {
    let (rx_tx, rx_rx) = mpsc::channel::<RaftRpc>();
    let mut server = TcpTransport::bind("127.0.0.1:0".parse().unwrap(), move |rpc| {
        rx_tx.send(rpc).is_ok()
    })
    .expect("bind server");
    let server_addr = server.local_addr();

    let mut client =
        TcpTransport::bind("127.0.0.1:0".parse().unwrap(), |_| true).expect("bind client");
    client.register_peer(2, server_addr);

    let rpc = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 1,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let frame = rpc.encode_frame().expect("encode");

    // Send, partition/reconnect several times, then unregister peer 2.
    for _ in 0..4 {
        client.send_frame(2, frame.clone());
        let got = rx_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server receives rpc");
        assert_eq!(got, rpc);

        let part = client.partition_handle();
        part.set_partitioned(true);
        client.send_frame(2, frame.clone());
        thread::sleep(Duration::from_millis(20));
        part.set_partitioned(false);
    }

    // Unregistering peer 2 must drop its writer stream from active_streams.
    client.unregister_peer(2);
    assert!(client.registered_peer_ids().is_empty());
    {
        let guard = client.active_streams.lock().unwrap();
        assert!(
            guard.is_empty(),
            "client active_streams must be empty after unregister, got {}",
            guard.len()
        );
    }

    // Wait briefly for server reader threads to observe EOF and exit, then trigger reap.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        reap_finished_readers(&server.reader_threads);
        let streams_empty = server.active_streams.lock().unwrap().is_empty();
        let readers_empty = server.reader_threads.lock().unwrap().is_empty();
        if streams_empty && readers_empty {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(server.active_streams.lock().unwrap().is_empty());
    assert!(server.reader_threads.lock().unwrap().is_empty());

    client.shutdown();
    server.shutdown();
}

#[test]
fn frame_of_the_previous_wire_version_is_not_delivered_and_ends_the_connection() {
    let (rx_tx, rx_rx) = mpsc::channel::<RaftRpc>();
    let mut server = TcpTransport::bind("127.0.0.1:0".parse().unwrap(), move |rpc| {
        rx_tx.send(rpc).is_ok()
    })
    .expect("bind server");

    let rpc = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 1,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let frame = rpc.encode_frame().expect("encode");
    let mut old_frame = frame.clone();
    old_frame[4..6].copy_from_slice(&1u16.to_le_bytes());

    // The old frame is refused and takes the connection with it: the current frame sent
    // after it on the same connection is never read.
    let mut old_peer = TcpStream::connect(server.local_addr()).expect("connect");
    old_peer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    old_peer.write_all(&old_frame).unwrap();
    old_peer.write_all(&frame).unwrap();
    let mut rest = Vec::new();
    let closed = old_peer.read_to_end(&mut rest);
    assert!(
        matches!(closed, Ok(0))
            || matches!(&closed, Err(e) if e.kind() == io::ErrorKind::ConnectionReset),
        "the server must close the connection, got {closed:?}"
    );
    assert!(rx_rx.try_recv().is_err(), "nothing may be delivered");

    let mut peer = TcpStream::connect(server.local_addr()).expect("connect");
    peer.write_all(&frame).unwrap();
    let got = rx_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("a current frame is delivered");
    assert_eq!(got, rpc);

    drop(peer);
    server.shutdown();
}
