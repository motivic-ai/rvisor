use rvisor_blob::{hash_data, hash_index};

use super::*;

#[test]
fn roundtrip_chunk_requests_and_responses() {
    let data_id = hash_data(b"hello p2p chunk");
    let index_id = hash_index(b"index payload");

    let reqs = [
        ChunkRequest::GetBlob { blob_id: data_id },
        ChunkRequest::GetChunk {
            blob_id: index_id,
            unit_idx: 7,
            offset: 65_536,
            len: 4096,
        },
    ];
    for req in reqs {
        let wire = encode_chunk_request(&req).expect("encode chunk request");
        let decoded = decode_chunk_request(&wire).expect("decode chunk request");
        assert_eq!(decoded, req);
    }

    let resps = [
        ChunkResponse::Data {
            bytes: vec![0xAB; 1024],
            total_len: 1024,
        },
        ChunkResponse::NotFound,
        ChunkResponse::Error("cache miss".into()),
    ];
    for resp in resps {
        let wire = encode_chunk_response(&resp).expect("encode chunk response");
        let decoded = decode_chunk_response(&wire).expect("decode chunk response");
        assert_eq!(decoded, resp);
    }
}

#[test]
fn roundtrip_tracker_requests_and_responses() {
    let c0 = ChunkKey::whole_blob(hash_data(b"chunk-0"));
    let c1 = ChunkKey::new(hash_data(b"chunk-1"), 3);
    let peer = PeerEndpoint::new("worker-01", "10.0.1.10:9100");
    let peer2 = PeerEndpoint::new("worker-02", "10.0.1.11:9100");

    let reqs = [
        TrackerRequest::Announce {
            az: "us-east-1a".into(),
            peer: peer.clone(),
            chunks: vec![c0, c1],
            ttl_ms: 60_000,
        },
        TrackerRequest::Withdraw {
            az: "us-east-1a".into(),
            peer_id: "worker-01".into(),
            chunks: vec![c1],
        },
        TrackerRequest::Heartbeat {
            az: "us-east-1a".into(),
            peer_id: "worker-01".into(),
            ttl_ms: 30_000,
        },
        TrackerRequest::Lookup {
            az: "us-east-1a".into(),
            chunks: vec![c0, c1],
            exclude_peer: Some("worker-03".into()),
            max_peers_per_chunk: 4,
        },
        TrackerRequest::Lookup {
            az: "us-east-1b".into(),
            chunks: vec![c0],
            exclude_peer: None,
            max_peers_per_chunk: 8,
        },
    ];
    for req in reqs {
        let wire = encode_tracker_request(&req).expect("encode tracker request");
        let decoded = decode_tracker_request(&wire).expect("decode tracker request");
        assert_eq!(decoded, req);
    }

    let resps = [
        TrackerResponse::Ack,
        TrackerResponse::LookupResult {
            plan: vec![
                ChunkPeerPlan {
                    chunk: c1,
                    seeder_count: 1,
                    peers: vec![peer.clone()],
                },
                ChunkPeerPlan {
                    chunk: c0,
                    seeder_count: 2,
                    peers: vec![peer2, peer],
                },
            ],
        },
        TrackerResponse::Error("overloaded".into()),
    ];
    for resp in resps {
        let wire = encode_tracker_response(&resp).expect("encode tracker response");
        let decoded = decode_tracker_response(&wire).expect("decode tracker response");
        assert_eq!(decoded, resp);
    }
}

#[test]
fn rejects_bad_magic_version_flags_and_trailing_bytes() {
    let valid = encode_chunk_request(&ChunkRequest::GetBlob {
        blob_id: hash_data(b"x"),
    })
    .unwrap();

    // Bad magic
    let mut bad_magic = valid.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        decode_chunk_request(&bad_magic),
        Err(P2pError::Protocol(_))
    ));

    // Unsupported version
    let mut bad_ver = valid.clone();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        decode_chunk_request(&bad_ver),
        Err(P2pError::UnsupportedVersion {
            found: 2,
            expected: 1
        })
    ));

    // Non-zero flags
    let mut bad_flags = valid.clone();
    bad_flags[7] = 1;
    assert!(matches!(
        decode_chunk_request(&bad_flags),
        Err(P2pError::Protocol(_))
    ));

    // Trailing bytes
    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(matches!(
        decode_chunk_request(&trailing),
        Err(P2pError::Protocol(_))
    ));

    // Truncated frame
    assert!(matches!(
        decode_chunk_request(&valid[..valid.len() - 1]),
        Err(P2pError::Protocol(_))
    ));
}

#[test]
fn rejects_oversized_counts_and_ids() {
    let chunk = ChunkKey::whole_blob(hash_data(b"z"));
    let too_many = vec![chunk; MAX_ANNOUNCE_CHUNKS + 1];
    let err = encode_tracker_request(&TrackerRequest::Announce {
        az: "us-east-1a".into(),
        peer: PeerEndpoint::new("w1", "127.0.0.1:1000"),
        chunks: too_many,
        ttl_ms: 1000,
    });
    assert!(matches!(err, Err(P2pError::Protocol(_))));

    let long_id = "a".repeat(MAX_ID_BYTES + 1);
    let err = encode_tracker_request(&TrackerRequest::Heartbeat {
        az: long_id,
        peer_id: "w1".into(),
        ttl_ms: 1000,
    });
    assert!(matches!(err, Err(P2pError::Protocol(_))));

    let err = encode_tracker_request(&TrackerRequest::Lookup {
        az: "us-east-1a".into(),
        chunks: vec![chunk],
        exclude_peer: None,
        max_peers_per_chunk: (MAX_PEERS_PER_CHUNK + 1) as u16,
    });
    assert!(matches!(err, Err(P2pError::Protocol(_))));

    let oversized_resp = ChunkResponse::Data {
        bytes: vec![0u8; MAX_P2P_FRAME_BYTES],
        total_len: MAX_P2P_FRAME_BYTES as u64,
    };
    assert!(matches!(
        encode_chunk_response(&oversized_resp),
        Err(P2pError::Protocol(_))
    ));
}
