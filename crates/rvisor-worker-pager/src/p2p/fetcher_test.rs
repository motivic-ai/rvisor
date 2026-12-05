use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Instant;

use rvisor_blob::{MemoryStore, hash_data};

use super::super::seeder::{ChunkSeederConfig, ChunkSeederServer, MemoryChunkSource};
use super::super::tracker::{AzChunkTracker, AzTrackerServer, AzTrackerServerConfig};
use super::*;

#[test]
fn peer_hit_offloads_s3_and_announces_downstream() {
    let origin = Arc::new(MemoryStore::new());
    let payload = vec![0x3Cu8; 32 * 1024];
    let blob_id = hash_data(&payload);
    origin.put(&blob_id, &payload).expect("put origin");

    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_srv = AzTrackerServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker");
    let tracker_client = Arc::new(AzTrackerClient::new(tracker_srv.local_addr()));

    // Seed worker 0 with the blob and announce it.
    let w0_source = Arc::new(MemoryChunkSource::new());
    w0_source.insert(blob_id, payload.clone());
    let w0_seeder = ChunkSeederServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&w0_source) as Arc<dyn ChunkSource>,
        ChunkSeederConfig::default(),
    )
    .expect("spawn w0 seeder");
    tracker_client
        .announce(
            "us-east-1a",
            PeerEndpoint::new("w0", w0_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(blob_id)],
            DEFAULT_ANNOUNCE_TTL,
        )
        .expect("announce w0");

    // Worker 1 fetches via P2pSeedingStore -> should hit w0 with zero S3 hits.
    let w1_source = Arc::new(MemoryChunkSource::new());
    let w1_store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new(),
        Arc::clone(&w1_source) as Arc<dyn ChunkSource>,
        P2pSeedingConfig::new("us-east-1a", PeerEndpoint::new("w1", "127.0.0.1:19001")),
    )
    .expect("create w1 store");

    let got = w1_store.get(&blob_id).expect("w1 get");
    assert_eq!(got, payload);
    let snap = w1_store.metrics().snapshot();
    assert_eq!(snap.peer_hits, 1);
    assert_eq!(snap.s3_hits, 0);
    assert_eq!(snap.peer_bytes, payload.len() as u64);
    assert!(w1_source.contains(&blob_id));

    // Worker 1 must have announced itself to the tracker.
    let plan = tracker.lookup_rarest_first(
        "us-east-1a",
        &[ChunkKey::whole_blob(blob_id)],
        Some("w0"),
        4,
    );
    assert_eq!(plan[0].seeder_count, 1);
    assert_eq!(plan[0].peers[0].peer_id, "w1");
}

#[test]
fn corrupt_peer_is_rejected_quarantined_and_recovered_from_origin() {
    struct BadSource;
    impl ChunkSource for BadSource {
        fn read_blob(&self, _blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError> {
            Ok(Some(b"byzantine-corrupted-payload".to_vec()))
        }
        fn read_chunk(
            &self,
            _blob_id: &BlobId,
            _offset: u64,
            _len: usize,
        ) -> Result<Option<(Vec<u8>, u64)>, P2pError> {
            Ok(Some((b"bad".to_vec(), 3)))
        }
    }

    let origin = Arc::new(MemoryStore::new());
    let payload = b"authentic-origin-bytes".to_vec();
    let blob_id = hash_data(&payload);
    origin.put(&blob_id, &payload).expect("put origin");

    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_srv = AzTrackerServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker");
    let tracker_client = Arc::new(AzTrackerClient::new(tracker_srv.local_addr()));

    let bad_seeder = ChunkSeederServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::new(BadSource),
        ChunkSeederConfig::default(),
    )
    .expect("spawn bad seeder");
    tracker_client
        .announce(
            "us-east-1a",
            PeerEndpoint::new("bad-peer", bad_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(blob_id)],
            DEFAULT_ANNOUNCE_TTL,
        )
        .expect("announce bad peer");

    let local_source = Arc::new(MemoryChunkSource::new());
    let store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new(),
        Arc::clone(&local_source) as Arc<dyn ChunkSource>,
        P2pSeedingConfig::new("us-east-1a", PeerEndpoint::new("w1", "127.0.0.1:19002")),
    )
    .expect("create store");

    let got = store.get(&blob_id).expect("recover from origin");
    assert_eq!(got, payload);
    assert!(store.is_peer_quarantined("bad-peer"));
    let snap = store.metrics().snapshot();
    assert_eq!(snap.peer_sha256_mismatches, 1);
    assert_eq!(snap.s3_hits, 1);
    assert_eq!(
        local_source.read_blob(&blob_id).expect("read"),
        Some(payload)
    );
}

#[test]
fn stalled_peer_triggers_s3_hedge_and_s3_wins() {
    struct SlowSource {
        delay: Duration,
    }
    impl ChunkSource for SlowSource {
        fn read_blob(&self, _blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError> {
            thread::sleep(self.delay);
            Ok(None)
        }
        fn read_chunk(
            &self,
            _blob_id: &BlobId,
            _offset: u64,
            _len: usize,
        ) -> Result<Option<(Vec<u8>, u64)>, P2pError> {
            thread::sleep(self.delay);
            Ok(None)
        }
    }

    let origin = Arc::new(MemoryStore::new());
    let payload = vec![0x7Au8; 16 * 1024];
    let blob_id = hash_data(&payload);
    origin.put(&blob_id, &payload).expect("put origin");

    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_srv = AzTrackerServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker");
    let tracker_client = Arc::new(AzTrackerClient::new(tracker_srv.local_addr()));

    let slow_seeder = ChunkSeederServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::new(SlowSource {
            delay: Duration::from_millis(450),
        }),
        ChunkSeederConfig::default(),
    )
    .expect("spawn slow seeder");
    tracker_client
        .announce(
            "us-east-1a",
            PeerEndpoint::new("slow-peer", slow_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(blob_id)],
            DEFAULT_ANNOUNCE_TTL,
        )
        .expect("announce slow peer");

    let store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new().with_timeout(Duration::from_secs(2)),
        Arc::new(MemoryChunkSource::new()),
        P2pSeedingConfig::new("us-east-1a", PeerEndpoint::new("w1", "127.0.0.1:19003"))
            .with_hedge_timeout(Duration::from_millis(80))
            .with_peer_timeout(Duration::from_secs(2)),
    )
    .expect("create store");

    let start = Instant::now();
    let got = store.get(&blob_id).expect("hedged s3 win");
    let elapsed = start.elapsed();

    assert_eq!(got, payload);
    assert!(
        elapsed < Duration::from_millis(350),
        "hedged S3 fetch took {:?}, expected < 350ms",
        elapsed
    );
    let snap = store.metrics().snapshot();
    assert_eq!(snap.s3_hedges_triggered, 1);
    assert_eq!(snap.s3_hedge_wins, 1);
    assert_eq!(snap.s3_hits, 1);
}

#[test]
fn fetch_batch_rarest_first_returns_all_blobs_in_input_order() {
    let origin = Arc::new(MemoryStore::new());
    let mut ids = Vec::new();
    let mut expected = Vec::new();
    for i in 0..8usize {
        let data = vec![(i as u8).wrapping_mul(17); 8192];
        let id = hash_data(&data);
        origin.put(&id, &data).expect("put origin");
        ids.push(id);
        expected.push((id, data));
    }

    let store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::new(DirectS3Directory),
        ChunkSeederClient::new(),
        Arc::new(MemoryChunkSource::new()),
        P2pSeedingConfig::new("us-east-1a", PeerEndpoint::new("w1", "127.0.0.1:19004")),
    )
    .expect("create store");

    let got = store
        .fetch_batch_rarest_first(&ids, 4)
        .expect("fetch_batch_rarest_first");
    assert_eq!(got, expected);
    assert_eq!(store.metrics().snapshot().s3_hits, 8);
}
