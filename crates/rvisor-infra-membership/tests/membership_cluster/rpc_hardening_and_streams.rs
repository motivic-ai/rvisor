use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::WalDurability;
use rvisor_infra_membership::{
    Locality, MAX_MEMBERSHIP_FRAME_PAYLOAD, MEMBERSHIP_FRAME_HEADER_LEN, MEMBERSHIP_FRAME_MAGIC,
    MEMBERSHIP_PROTOCOL_VERSION, MembershipClient, MembershipConfig, MembershipError,
    MembershipEvent, MembershipFrameHeader, MembershipMessage, MembershipServer,
    MembershipServerConfig, read_membership_frame, write_membership_frame,
};
use rvisor_protocol::{JoinRequest, LeaseTerm, WorkerId};

use crate::harness::{MembershipCluster, make_join_request};

// --- Test 6: Server rejects spoofed headers safely & shuts down cleanly with active subscribers ---

#[test]
fn rpc_server_rejects_spoofed_frames_and_shuts_down_cleanly_with_active_subscribers() {
    let cluster = MembershipCluster::start_3node(
        "server-hygiene",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_addr = cluster.rpc_addr(leader.node_id());

    // Open 3 live event subscribers so the server has blocked streaming threads.
    let mut streams = Vec::new();
    for _ in 0..3 {
        let c = MembershipClient::connect(leader_addr).expect("connect sub");
        streams.push(c.subscribe_events(false).expect("subscribe"));
    }

    // Send a spoofed oversized RVMB header (claiming payload > MAX_MEMBERSHIP_FRAME_PAYLOAD) on raw TCP.
    {
        let mut raw = TcpStream::connect(leader_addr).expect("raw connect");
        let mut spoofed = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];
        spoofed[0..4].copy_from_slice(&MEMBERSHIP_FRAME_MAGIC);
        spoofed[4..6].copy_from_slice(&MEMBERSHIP_PROTOCOL_VERSION.to_le_bytes());
        spoofed[6..8].copy_from_slice(&1u16.to_le_bytes());
        spoofed[8..12].copy_from_slice(&(MAX_MEMBERSHIP_FRAME_PAYLOAD + 1).to_le_bytes());
        raw.write_all(&spoofed).expect("write spoofed header");
    }

    // Send a spoofed 15 MiB header followed by immediate EOF (must not OOM server).
    {
        let mut raw = TcpStream::connect(leader_addr).expect("raw connect 2");
        let hdr = MembershipFrameHeader {
            version: MEMBERSHIP_PROTOCOL_VERSION,
            msg_type: 3,
            payload_len: 15 * 1024 * 1024,
            correlation_id: 99,
        };
        raw.write_all(&hdr.encode()).expect("write large header");
        raw.write_all(&[0u8; 8]).expect("write short body");
    }

    // Healthy client still joins cleanly and all 3 subscribers receive the event!
    let mut healthy = MembershipClient::connect(leader_addr).expect("healthy client");
    let joined = healthy
        .join(make_join_request("healthy-after-spoof", 16_001, false, 1))
        .expect("healthy join succeeds");
    for s in &mut streams {
        let ev = s
            .recv_timeout(Duration::from_millis(500))
            .expect("subscriber received join");
        assert_eq!(ev, MembershipEvent::WorkerJoined(joined.record.clone()));
    }

    // Shutting down the server while all 3 subscribers are still connected MUST complete promptly!
    let t0 = Instant::now();
    cluster.servers[&leader.node_id()].shutdown();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "server shutdown stalled with active subscribers: {:?}",
        t0.elapsed()
    );
    for s in streams {
        s.close();
    }
}

// --- Test 8 (Blocker #1): Slowloris DoS protection (idle, partial header, and 1-byte trickle) ---

#[test]
fn slowloris_idle_header_and_trickle_connections_disconnected_promptly() {
    let cluster = MembershipCluster::start_3node(
        "slowloris",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    let srv_cfg = MembershipServerConfig {
        max_connections: 8,
        idle_read_timeout: Duration::from_millis(120),
        frame_read_timeout: Duration::from_millis(150),
        subscriber_probe_interval: Duration::from_millis(30),
        ..MembershipServerConfig::default()
    };
    let server = MembershipServer::bind_with_config(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&leader),
        srv_cfg,
    )
    .expect("bind slowloris-hardened server");
    let addr = server.local_addr();

    let wait_for_conns = |expected: usize, label: &str| {
        let dl = Instant::now() + Duration::from_secs(2);
        while server.active_connections() != expected && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            server.active_connections(),
            expected,
            "{label}: expected active_connections={expected}"
        );
    };

    // 1. Idle slowloris: connect and send 0 bytes -> disconnected after idle_read_timeout (120 ms).
    let mut idle_sock = TcpStream::connect(addr).expect("connect idle");
    wait_for_conns(1, "idle accepted");
    let t_idle = Instant::now();
    wait_for_conns(0, "idle disconnected");
    assert!(t_idle.elapsed() >= Duration::from_millis(100));
    let mut eof_buf = [0u8; 1];
    assert_eq!(idle_sock.read(&mut eof_buf).unwrap_or(0), 0);
    drop(idle_sock);

    // 2. Partial-header slowloris: send 1 byte then stall -> disconnected after frame_read_timeout (150 ms).
    let mut partial_sock = TcpStream::connect(addr).expect("connect partial");
    partial_sock.write_all(b"R").expect("write 1 byte");
    wait_for_conns(1, "partial accepted");
    let t_partial = Instant::now();
    wait_for_conns(0, "partial-header disconnected");
    assert!(t_partial.elapsed() >= Duration::from_millis(100));
    drop(partial_sock);

    // 3. Trickle slowloris: send valid header claiming 1 MiB payload, then trickle 1 byte every 20 ms!
    //    Total monotonic frame_read_timeout (150 ms) MUST sever the connection despite continuous bytes.
    let trickle_accepted = Arc::new(AtomicBool::new(false));
    let trickle_accepted_bg = Arc::clone(&trickle_accepted);
    let trickle_handle = thread::spawn(move || {
        let mut sock = TcpStream::connect(addr).expect("connect trickle");
        let _ = sock.set_nodelay(true);
        let hdr = MembershipFrameHeader {
            version: MEMBERSHIP_PROTOCOL_VERSION,
            msg_type: 3, // Join
            payload_len: 1_000_000,
            correlation_id: 77,
        };
        let _ = sock.write_all(&hdr.encode());
        trickle_accepted_bg.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if sock.write_all(&[0x41]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    while !trickle_accepted.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(2));
    }
    wait_for_conns(1, "trickle accepted");
    let t_trickle = Instant::now();
    wait_for_conns(0, "1-byte-trickle disconnected");
    assert!(
        t_trickle.elapsed() < Duration::from_millis(900),
        "trickle slowloris stayed open too long: {:?}",
        t_trickle.elapsed()
    );
    trickle_handle.join().expect("join trickle thread");

    // Healthy client still joins cleanly!
    let mut healthy = MembershipClient::connect(addr).expect("healthy connect");
    let joined = healthy
        .join(make_join_request("after-slowloris", 18_001, false, 1))
        .expect("healthy join succeeds");
    assert_eq!(joined.response.worker_id, 1);

    server.shutdown();
}

// --- Test 9 (Major #2): Disconnected TCP SubscribeEvents clients cleaned up on quiet cluster ---

#[test]
fn disconnected_subscribe_client_cleaned_up_on_quiet_cluster() {
    let cluster = MembershipCluster::start_3node(
        "quiet-sub-cleanup",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    let server = MembershipServer::bind_with_config(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&leader),
        MembershipServerConfig {
            subscriber_probe_interval: Duration::from_millis(25),
            ..MembershipServerConfig::default()
        },
    )
    .expect("bind server");
    let addr = server.local_addr();

    let mut subs = Vec::new();
    for _ in 0..3 {
        let c = MembershipClient::connect(addr).expect("connect sub");
        subs.push(c.subscribe_events(false).expect("subscribe"));
    }
    assert_eq!(server.active_connections(), 3);
    assert_eq!(leader.subscriber_count(), 3);

    // Close all 3 subscribers while ZERO membership events happen on the cluster!
    for s in subs {
        s.close();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while (server.active_connections() > 0 || leader.subscriber_count() > 0)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        server.active_connections(),
        0,
        "disconnected subscriber connections leaked on quiet cluster"
    );
    assert_eq!(
        leader.subscriber_count(),
        0,
        "disconnected EventHub slots leaked on quiet cluster"
    );

    server.shutdown();
}

// --- Test 10 (Major #3): Lagged TCP subscriber closes connection instead of silently losing departures ---

#[test]
fn lagged_tcp_subscriber_disconnects_instead_of_silently_dropping_departures() {
    let cluster = MembershipCluster::start_3node(
        "lag-disconnect",
        WalDurability::WriteOnly,
        MembershipConfig {
            lease_duration_ms: 150,
            fence_margin_ms: 20,
            sweep_interval: Duration::from_millis(50),
            ..MembershipConfig::default()
        },
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    // Join 12 workers on short leases so they expire together in one atomic
    // `ExpireLeases` Raft command (which publishes via `EventHub::publish_batch`).
    let batch: Vec<(JoinRequest, Locality)> = (1..=12u8)
        .map(|i| {
            (
                make_join_request(&format!("lag-w-{i:02}"), 19_000 + u16::from(i), true, i),
                Locality::new("us-east-1", "us-east-1a", "vpc-lag"),
            )
        })
        .collect();
    let _outcomes = leader.join_batch(batch).expect("join_batch 12");

    // Tiny subscriber queue (cap = 2): one 12-departure `publish_batch` deterministically
    // overflows the subscriber queue regardless of OS TCP buffering or scheduler speed!
    let server = MembershipServer::bind_with_config(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&leader),
        MembershipServerConfig {
            subscriber_queue_cap: 2,
            subscriber_probe_interval: Duration::from_millis(20),
            ..MembershipServerConfig::default()
        },
    )
    .expect("bind lag server");
    let addr = server.local_addr();

    let sub_client = MembershipClient::connect(addr).expect("connect sub");
    let mut stream = sub_client.subscribe_events(false).expect("subscribe");

    // Server MUST sever the lagged TCP connection as soon as the 12-worker lease-expiry
    // wave overflows the 2-slot subscriber queue!
    let mut disconnected = false;
    let mut received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match stream.recv_timeout(Duration::from_millis(250)) {
            Ok(_) => received += 1,
            Err(MembershipError::Timeout) => continue,
            Err(MembershipError::Io(_)) | Err(MembershipError::ConnectionPoisoned) => {
                disconnected = true;
                break;
            }
            Err(other) => panic!("unexpected error draining lagged stream: {other:?}"),
        }
    }
    assert!(
        disconnected,
        "lagged TCP subscriber was not disconnected (received {received} events)"
    );
    assert!(
        received < 12,
        "lagged subscriber should have been cut off before delivering all 12 departures"
    );

    // Join one fresh healthy worker and reconnect with `send_initial_workers = true`
    // to verify clean state resync (all 12 expired workers absent, fresh worker present).
    let fresh = leader
        .join_with_locality(
            make_join_request("lag-fresh", 19_999, false, 99),
            Locality::new("us-east-1", "us-east-1a", "vpc-lag"),
        )
        .expect("join fresh worker");

    let resync_client = MembershipClient::connect(addr).expect("reconnect");
    let mut resync_stream = resync_client
        .subscribe_events(true)
        .expect("resync subscribe");
    let ev = resync_stream
        .recv_timeout(Duration::from_secs(1))
        .expect("initial resync event");
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            assert_eq!(rec.worker_id, fresh.response.worker_id);
        }
        other => panic!("unexpected event during resync: {other:?}"),
    }

    resync_stream.close();
    server.shutdown();
}

// --- Test 11 (Major #4): Race-free snapshot-to-stream handoff (no out-of-order Depart or dup Drain) ---

#[test]
fn subscribe_initial_snapshot_handoff_no_out_of_order_or_duplicate_draining() {
    let cluster = MembershipCluster::start_3node(
        "handoff-race",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let addr = cluster.rpc_addr(leader.node_id());

    // 1. Seed a draining worker and verify initial snapshot delivers Join + Drain once with zero duplicates.
    let w1 = leader
        .join(make_join_request("w-draining-seed", 20_001, true, 1))
        .expect("join seed");
    leader
        .mark_draining(w1.response.worker_id, w1.response.lease_term, 45_000)
        .expect("drain seed");

    let c = MembershipClient::connect(addr).expect("connect");
    let mut s = c.subscribe_events(true).expect("subscribe with snapshot");
    let e1 = s.recv_timeout(Duration::from_millis(500)).expect("join");
    let e2 = s.recv_timeout(Duration::from_millis(500)).expect("drain");
    assert!(matches!(e1, MembershipEvent::WorkerJoined(ref r) if r.worker_id == 1));
    assert_eq!(
        e2,
        MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: w1.response.lease_term,
            drain_until_ms: 45_000,
        }
    );
    assert!(matches!(
        s.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));
    s.close();

    // 2. Churn `Join(T_k) -> Drain(T_k) -> CloudTerminated(T_k) -> Rejoin(T_{k+1})` concurrently
    //    while subscribing repeatedly with `send_initial_workers = true`.
    //    Monotonic `event_seq` cutoff guarantees LeaseTerm NEVER regresses on the stream!
    let stop_churn = Arc::new(AtomicBool::new(false));
    let stop_churn_bg = Arc::clone(&stop_churn);
    let leader_bg = Arc::clone(&leader);
    let churner = thread::spawn(move || {
        let mut iter = 0u64;
        while !stop_churn_bg.load(Ordering::Acquire) {
            iter += 1;
            let out = leader_bg
                .join(make_join_request("w-churn-identity", 20_002, true, 2))
                .expect("churn join");
            let _ = leader_bg.mark_draining(
                out.response.worker_id,
                out.response.lease_term,
                30_000 + iter,
            );
            let _ = leader_bg.mark_cloud_terminated(out.response.worker_id);
        }
    });

    for _ in 0..8 {
        let sub_c = MembershipClient::connect(addr).expect("sub connect");
        let mut sub_s = sub_c.subscribe_events(true).expect("subscribe churn");
        let mut max_term_seen: HashMap<WorkerId, LeaseTerm> = HashMap::new();
        let mut seen_draining: HashSet<(WorkerId, LeaseTerm, u64)> = HashSet::new();

        for _ in 0..12 {
            let ev = sub_s
                .recv_timeout(Duration::from_secs(2))
                .expect("churn event");
            match ev {
                MembershipEvent::WorkerJoined(rec) => {
                    let prev = max_term_seen.entry(rec.worker_id).or_insert(LeaseTerm(0));
                    assert!(
                        rec.lease_term > *prev,
                        "out-of-order or duplicate WorkerJoined: {:?} after {:?}",
                        rec.lease_term,
                        *prev
                    );
                    *prev = rec.lease_term;
                }
                MembershipEvent::WorkerDraining {
                    worker_id,
                    lease_term,
                    drain_until_ms,
                } => {
                    let prev = max_term_seen
                        .get(&worker_id)
                        .copied()
                        .unwrap_or(LeaseTerm(0));
                    assert!(
                        lease_term >= prev,
                        "stale WorkerDraining({lease_term:?}) arrived after newer term {prev:?}"
                    );
                    assert!(
                        seen_draining.insert((worker_id, lease_term, drain_until_ms)),
                        "duplicate WorkerDraining for ({worker_id}, {lease_term:?}, {drain_until_ms})"
                    );
                }
                MembershipEvent::WorkerDeparted {
                    worker_id,
                    lease_term,
                    ..
                } => {
                    let prev = max_term_seen
                        .get(&worker_id)
                        .copied()
                        .unwrap_or(LeaseTerm(0));
                    assert!(
                        lease_term >= prev,
                        "out-of-order WorkerDeparted({lease_term:?}) arrived after newer Join({prev:?})!"
                    );
                }
                MembershipEvent::WorkerCordoned { .. }
                | MembershipEvent::WorkerUncordoned { .. }
                | MembershipEvent::GroupReplicasUpdated { .. }
                | MembershipEvent::RegionStatusChanged(_) => {}
            }
        }
        sub_s.close();
    }

    stop_churn.store(true, Ordering::Release);
    churner.join().expect("join churner");
}

// --- Test 12 (Major #5): Stream poisoning on MembershipClient & RemoteEventStream ---

#[test]
fn client_and_event_stream_poisoning_on_timeout_and_partial_frames() {
    // Part A: MembershipClient timeout poisons stream so stale replies can never desync future calls.
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock stall server");
        let addr = listener.local_addr().unwrap();
        let mock = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_membership_frame(&mut s);
                // Hold open without replying until client disconnects.
                let mut buf = [0u8; 16];
                let _ = s.read(&mut buf);
            }
        });

        let mut client =
            MembershipClient::connect_timeout(addr, Duration::from_millis(80)).expect("connect");
        assert!(matches!(client.ping(), Err(MembershipError::Timeout)));
        assert!(client.is_poisoned());
        assert!(matches!(
            client.ping(),
            Err(MembershipError::ConnectionPoisoned)
        ));
        drop(client);
        mock.join().expect("join mock");
    }

    // Part B: MembershipClient correlation_id mismatch poisons stream immediately.
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock corr server");
        let addr = listener.local_addr().unwrap();
        let mock = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_membership_frame(&mut s);
                let wrong_reply = MembershipMessage::Pong {
                    node_id: 1,
                    is_leader: true,
                    leader_id: Some(1),
                    leader_term: rvisor_protocol::LeaderTerm(1),
                    commit_index: 1,
                };
                let _ = write_membership_frame(&mut s, 9999, &wrong_reply);
            }
        });

        let mut client = MembershipClient::connect(addr).expect("connect");
        assert!(matches!(client.ping(), Err(MembershipError::Wire(_))));
        assert!(client.is_poisoned());
        assert!(matches!(
            client.ping(),
            Err(MembershipError::ConnectionPoisoned)
        ));
        drop(client);
        mock.join().expect("join mock");
    }

    // Part C: RemoteEventStream keeps stream healthy on byte-0 idle timeout,
    //         and poisons stream on mid-frame partial-header timeout!
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock event server");
        let addr = listener.local_addr().unwrap();
        let mock = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let (hdr, _) = read_membership_frame(&mut s).expect("read subscribe");
                write_membership_frame(
                    &mut s,
                    hdr.correlation_id,
                    &MembershipMessage::SubscribeEventsAck {
                        ok: true,
                        error: None,
                    },
                )
                .expect("write ack");

                // Pause 90 ms (client polls with 30 ms idle timeout -> must NOT poison).
                thread::sleep(Duration::from_millis(90));
                let good_ev = MembershipEvent::WorkerDraining {
                    worker_id: 42,
                    lease_term: LeaseTerm(7),
                    drain_until_ms: 10_000,
                };
                write_membership_frame(&mut s, 1, &MembershipMessage::Event(good_ev))
                    .expect("write good event");

                // Now send ONLY 5 bytes of the next frame header and stall -> MUST poison stream!
                let _ = s.write_all(&MEMBERSHIP_FRAME_MAGIC);
                let _ = s.write_all(&[1]);
                let _ = s.flush();
                let mut sink = [0u8; 16];
                let _ = s.read(&mut sink);
            }
        });

        let client = MembershipClient::connect(addr).expect("connect event mock");
        let mut stream = client.subscribe_events(false).expect("subscribe");
        stream.set_frame_read_timeout(Duration::from_millis(80));

        // 1. Byte-0 idle timeout leaves stream clean and usable.
        assert!(matches!(
            stream.recv_timeout(Duration::from_millis(30)),
            Err(MembershipError::Timeout)
        ));
        assert!(
            !stream.is_poisoned(),
            "clean byte-0 idle timeout must not poison RemoteEventStream"
        );

        // 2. Subsequent full event frame arrives cleanly!
        let ev = stream
            .recv_timeout(Duration::from_millis(500))
            .expect("valid event after idle timeout");
        assert_eq!(
            ev,
            MembershipEvent::WorkerDraining {
                worker_id: 42,
                lease_term: LeaseTerm(7),
                drain_until_ms: 10_000,
            }
        );

        // 3. Partial 5-byte frame stalls past `frame_read_timeout` (80 ms) -> poisons stream!
        assert!(matches!(
            stream.recv_timeout(Duration::from_millis(500)),
            Err(MembershipError::Timeout)
        ));
        assert!(
            stream.is_poisoned(),
            "mid-frame timeout must poison RemoteEventStream"
        );
        assert!(matches!(
            stream.recv_timeout(Duration::from_millis(50)),
            Err(MembershipError::ConnectionPoisoned)
        ));
        stream.close();
        mock.join().expect("join event mock");
    }
}
