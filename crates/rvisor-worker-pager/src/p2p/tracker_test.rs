use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rvisor_blob::hash_data;

use super::*;

#[test]
fn az_isolation_and_rarest_first_ordering() {
    let tracker = AzChunkTracker::new();
    let now = Instant::now();
    let ttl = Duration::from_secs(60);

    let c_rare = ChunkKey::whole_blob(hash_data(b"rare-chunk"));
    let c_mid = ChunkKey::whole_blob(hash_data(b"mid-chunk"));
    let c_common = ChunkKey::whole_blob(hash_data(b"common-chunk"));

    let p1 = PeerEndpoint::new("w1", "10.0.0.1:9000");
    let p2 = PeerEndpoint::new("w2", "10.0.0.2:9000");
    let p3 = PeerEndpoint::new("w3", "10.0.0.3:9000");
    let p_other_az = PeerEndpoint::new("w4", "10.0.1.4:9000");

    tracker.announce_at("us-east-1a", p1, &[c_rare, c_mid, c_common], ttl, now);
    tracker.announce_at("us-east-1a", p2, &[c_mid, c_common], ttl, now);
    tracker.announce_at("us-east-1a", p3, &[c_common], ttl, now);
    tracker.announce_at(
        "us-east-1b",
        p_other_az,
        &[c_rare, c_mid, c_common],
        ttl,
        now,
    );

    let plan = tracker.lookup_rarest_first_at(
        "us-east-1a",
        &[c_common, c_mid, c_rare],
        None,
        8,
        now + Duration::from_secs(1),
    );
    assert_eq!(plan.len(), 3);
    assert_eq!(plan[0].chunk, c_rare);
    assert_eq!(plan[0].seeder_count, 1);
    assert_eq!(plan[1].chunk, c_mid);
    assert_eq!(plan[1].seeder_count, 2);
    assert_eq!(plan[2].chunk, c_common);
    assert_eq!(plan[2].seeder_count, 3);

    // Ensure no peer from us-east-1b leaked into us-east-1a.
    for item in &plan {
        assert!(item.peers.iter().all(|p| p.peer_id != "w4"));
    }

    // Lookup in us-east-1b sees only w4.
    let plan_b = tracker.lookup_rarest_first_at("us-east-1b", &[c_rare], None, 8, now);
    assert_eq!(plan_b[0].peers.len(), 1);
    assert_eq!(plan_b[0].peers[0].peer_id, "w4");
}

#[test]
fn peer_striping_rotates_first_candidate_across_lookups() {
    let tracker = AzChunkTracker::new();
    let now = Instant::now();
    let ttl = Duration::from_secs(60);
    let chunk = ChunkKey::whole_blob(hash_data(b"striped-chunk"));

    for i in 0..4 {
        tracker.announce_at(
            "us-east-1a",
            PeerEndpoint::new(format!("w{i}"), format!("10.0.0.{i}:9000")),
            &[chunk],
            ttl,
            now,
        );
    }

    let mut first_peers = HashSet::new();
    for _ in 0..4 {
        let plan = tracker.lookup_rarest_first_at("us-east-1a", &[chunk], None, 4, now);
        first_peers.insert(plan[0].peers[0].peer_id.clone());
    }
    assert_eq!(first_peers.len(), 4);
}

#[test]
fn ttl_expiry_heartbeat_and_withdraw() {
    let tracker = AzChunkTracker::new();
    let t0 = Instant::now();
    let c0 = ChunkKey::whole_blob(hash_data(b"ttl-c0"));
    let c1 = ChunkKey::whole_blob(hash_data(b"ttl-c1"));

    tracker.announce_at(
        "us-east-1a",
        PeerEndpoint::new("w1", "10.0.0.1:9000"),
        &[c0, c1],
        Duration::from_secs(10),
        t0,
    );
    tracker.withdraw("us-east-1a", "w1", &[c1]);
    let st = tracker.stats();
    assert_eq!(st.active_peers, 1);
    assert_eq!(st.tracked_chunks, 1);
    assert_eq!(st.total_entries, 1);

    assert!(tracker.heartbeat_at(
        "us-east-1a",
        "w1",
        Duration::from_secs(30),
        t0 + Duration::from_secs(5),
    ));
    let plan =
        tracker.lookup_rarest_first_at("us-east-1a", &[c0], None, 4, t0 + Duration::from_secs(20));
    assert_eq!(plan[0].seeder_count, 1);

    let evicted = tracker.evict_expired(t0 + Duration::from_secs(36));
    assert_eq!(evicted, 1);
    assert_eq!(tracker.stats(), TrackerStats::default());
}

#[test]
fn tcp_tracker_server_and_client_roundtrip() {
    let tracker = Arc::new(AzChunkTracker::new());
    let server = AzTrackerServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker server");

    let client = AzTrackerClient::new(server.local_addr());
    let c0 = ChunkKey::whole_blob(hash_data(b"rpc-c0"));
    let c1 = ChunkKey::whole_blob(hash_data(b"rpc-c1"));

    client
        .announce(
            "us-east-1a",
            PeerEndpoint::new("w1", "127.0.0.1:10001"),
            vec![c0, c1],
            Duration::from_secs(60),
        )
        .expect("announce");
    client
        .heartbeat("us-east-1a", "w1", Duration::from_secs(60))
        .expect("heartbeat");

    let plan = client
        .lookup_rarest_first("us-east-1a", vec![c0, c1], Some("w2".into()), 4)
        .expect("lookup");
    assert_eq!(plan.len(), 2);
    assert_eq!(plan[0].seeder_count, 1);
    assert!(client.wire_bytes_total() > 0);
    assert_eq!(client.rpc_count(), 3);

    client
        .withdraw("us-east-1a", "w1", vec![c1])
        .expect("withdraw");
    let plan2 = client
        .lookup_rarest_first("us-east-1a", vec![c1], None, 4)
        .expect("lookup after withdraw");
    assert_eq!(plan2[0].seeder_count, 0);
}
