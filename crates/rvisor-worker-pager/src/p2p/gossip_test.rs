use rvisor_blob::hash_data;

use super::*;

#[test]
fn bloom_filter_zero_false_negatives_and_bounded_false_positives() {
    let inserted_count = 256usize;
    let mut filter = ChunkBloomFilter::with_defaults(inserted_count);

    let inserted: Vec<ChunkKey> = (0..inserted_count)
        .map(|i| ChunkKey::whole_blob(hash_data(format!("inserted-{i}").as_bytes())))
        .collect();
    for key in &inserted {
        filter.insert(key);
    }

    // Zero false negatives.
    for key in &inserted {
        assert!(filter.may_contain(key));
    }

    // Encode/decode roundtrip.
    let encoded = filter.encode();
    let decoded = ChunkBloomFilter::decode(&encoded).expect("decode bloom filter");
    assert_eq!(decoded, filter);

    // False positive rate over 1000 unseen keys should be well under 5% (theoretical ~0.8%).
    let probe_count = 1000usize;
    let mut fp = 0usize;
    for i in 0..probe_count {
        let key = ChunkKey::whole_blob(hash_data(format!("unseen-{i}").as_bytes()));
        if decoded.may_contain(&key) {
            fp += 1;
        }
    }
    assert!(
        fp < 50,
        "false positive count {fp}/{probe_count} exceeded 5% bound"
    );
}

#[test]
fn gossip_mesh_convergence_and_az_isolation() {
    let mesh = GossipBloomMesh::with_defaults(64);
    let c0 = ChunkKey::whole_blob(hash_data(b"gossip-c0"));
    let c1 = ChunkKey::whole_blob(hash_data(b"gossip-c1"));

    for i in 0..8 {
        mesh.register_peer(
            "us-east-1a",
            PeerEndpoint::new(format!("w{i}"), format!("10.0.0.{i}:9100")),
        );
    }
    mesh.publish_chunk("us-east-1a", PeerEndpoint::new("w0", "10.0.0.0:9100"), c0);
    mesh.publish_chunk("us-east-1a", PeerEndpoint::new("w1", "10.0.0.1:9100"), c1);
    mesh.publish_chunk("us-east-1b", PeerEndpoint::new("wb0", "10.1.0.0:9100"), c0);

    // Run 4 gossip rounds (fanout 3) -> 8 nodes should converge completely.
    for _ in 0..4 {
        let stats = mesh.gossip_round("us-east-1a", 3);
        assert!(stats.gossip_bytes > 0);
        assert!(stats.messages_exchanged > 0);
    }
    assert!(mesh.total_gossip_bytes() > 0);

    for i in 2..8 {
        let pid = format!("w{i}");
        let plan = mesh.lookup_rarest_first("us-east-1a", &[c0, c1], Some(&pid), 4);
        assert_eq!(plan.len(), 2);
        for item in &plan {
            assert!(
                item.seeder_count >= 1,
                "peer {pid} should see seeder after convergence"
            );
            assert!(item.peers.iter().all(|p| p.peer_id != "wb0"));
        }
    }
}
