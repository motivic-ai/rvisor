#![forbid(unsafe_code)]

//! Live end-to-end integration tests for intra-AZ P2P chunk seeding, SVID mTLS 1.3
//! authentication/RBAC, corrupt-peer quarantine, hedged S3 fallback, tracker resilience,
//! and gossip Bloom-filter discovery.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls_pki_types::ServerName;
use rvisor_blob::{
    BlobId, BlobStore, MemoryStore, MockS3Server, S3Api, S3Config, S3RequestCounter, S3Store,
    hash_data,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config,
    now_unix_secs,
};
use rvisor_worker_pager::{
    AzChunkTracker, AzTrackerClient, AzTrackerServer, AzTrackerServerConfig, CacheConfig, ChunkKey,
    ChunkSeederClient, ChunkSeederConfig, ChunkSeederServer, ChunkSource, GossipBloomDirectory,
    GossipBloomMesh, MemoryChunkSource, P2pError, P2pMetrics, P2pSeedingConfig, P2pSeedingStore,
    PagerBlobStore, PagerCache, PeerDirectory, PeerEndpoint, build_peer_stream_mtls_configs,
    parse_server_name,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-east-1";
const AZ_A: &str = "us-east-1a";
const AZ_B: &str = "us-east-1b";
const BUCKET: &str = "rvisor-p2p-test";

fn ephemeral_loopback() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn p2p_server_name() -> ServerName<'static> {
    parse_server_name("pager.rvisor.internal").expect("valid SNI server name")
}

fn new_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_worker_mtls(
    authority: &TwoLoopAuthority,
    now: i64,
    worker_name: &str,
) -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, worker_name))
        .expect("worker SVID");
    let leaf = authority
        .issue_leaf(&svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue worker leaf");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("RotatingSvidStore"));
    let trust_bundle = authority.trust_bundle_store();
    build_peer_stream_mtls_configs(resolver, trust_bundle, TRUST_DOMAIN, REGION)
        .expect("build worker mTLS configs")
}

fn deterministic_blob(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(seed as usize)) & 0xFF) as u8)
        .collect()
}

fn mock_s3_store(server: &MockS3Server, counter: Arc<S3RequestCounter>) -> Arc<S3Store> {
    let cfg =
        S3Config::new(server.endpoint(), REGION, BUCKET, "test-ak", "test-sk").with_max_retries(0);
    Arc::new(
        S3Store::new(cfg)
            .expect("create S3Store")
            .with_request_counter(counter),
    )
}

#[test]
fn fanout_1_to_8_over_svid_mtls_offloads_s3_and_preserves_integrity() {
    let now = now_unix_secs();
    let authority = new_authority(now);
    let tmp = tempfile::tempdir().expect("tempdir");

    let mock_s3 = MockS3Server::start_with_bucket(BUCKET, false).expect("start MockS3Server");
    let s3_counter = Arc::new(S3RequestCounter::default());
    let origin = mock_s3_store(&mock_s3, Arc::clone(&s3_counter));

    // Upload 16 x 64 KiB blobs to MockS3Server.
    const NUM_BLOBS: usize = 16;
    const BLOB_LEN: usize = 64 * 1024;
    let mut blobs: Vec<(BlobId, Vec<u8>)> = Vec::with_capacity(NUM_BLOBS);
    for i in 0..NUM_BLOBS {
        let data = deterministic_blob((i as u8).wrapping_add(1), BLOB_LEN);
        let id = hash_data(&data);
        origin.put(&id, &data).expect("upload blob to MockS3");
        blobs.push((id, data));
    }
    assert_eq!(s3_counter.snapshot().get(S3Api::GetObject), 0);

    // Start mTLS-protected AzTrackerServer.
    let (tracker_srv_tls, _) = issue_worker_mtls(&authority, now, "tracker-az-a");
    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_server = AzTrackerServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default().with_tls_config(tracker_srv_tls),
    )
    .expect("spawn mTLS AzTrackerServer");

    // Spin up 8 workers with real mTLS 1.3 ChunkSeederServer + P2pSeedingStore + PagerCache.
    const NUM_WORKERS: usize = 8;
    struct WorkerNode {
        _seeder: ChunkSeederServer,
        store: Arc<P2pSeedingStore<S3Store>>,
        cache: Arc<PagerCache>,
    }

    let mut workers = Vec::with_capacity(NUM_WORKERS);
    for idx in 0..NUM_WORKERS {
        let name = format!("worker-{idx}");
        let (srv_tls, cli_tls) = issue_worker_mtls(&authority, now, &name);
        let local_source = Arc::new(MemoryChunkSource::new());
        let seeder = ChunkSeederServer::spawn_until_stopped(
            ephemeral_loopback(),
            Arc::clone(&local_source) as Arc<dyn ChunkSource>,
            ChunkSeederConfig::default().with_tls_config(srv_tls),
        )
        .expect("spawn mTLS ChunkSeederServer");

        let tracker_client = Arc::new(
            AzTrackerClient::new(tracker_server.local_addr())
                .with_timeout(Duration::from_secs(2))
                .with_tls_config(Arc::clone(&cli_tls), p2p_server_name()),
        );
        let seeder_client = ChunkSeederClient::new()
            .with_timeout(Duration::from_secs(2))
            .with_tls_config(cli_tls, p2p_server_name());

        let endpoint = PeerEndpoint::new(&name, seeder.local_addr().to_string());
        let p2p_store = Arc::new(
            P2pSeedingStore::new(
                Arc::clone(&origin),
                tracker_client as Arc<dyn PeerDirectory>,
                seeder_client,
                local_source as Arc<dyn ChunkSource>,
                P2pSeedingConfig::new(AZ_A, endpoint)
                    .with_hedge_timeout(Duration::from_millis(500))
                    .with_peer_timeout(Duration::from_secs(2)),
            )
            .expect("create P2pSeedingStore"),
        );

        let cache_dir = tmp.path().join(format!("cache-{idx}"));
        let cache = Arc::new(
            PagerCache::open(
                CacheConfig::new(cache_dir),
                Arc::clone(&p2p_store) as Arc<dyn PagerBlobStore>,
            )
            .expect("open PagerCache"),
        );

        workers.push(WorkerNode {
            _seeder: seeder,
            store: p2p_store,
            cache,
        });
    }

    // Worker 0 warms its PagerCache from origin S3 and announces all blobs to the AZ tracker.
    for (id, expected) in &blobs {
        workers[0]
            .cache
            .prefetch_range(*id, 0, expected.len() as u64)
            .expect("worker-0 prefetch");
        let cached = workers[0]
            .cache
            .read_cached_blob(id)
            .expect("read cached")
            .expect("present in worker-0 cache");
        assert_eq!(&cached, expected);
    }

    // Workers 1..8 fan out concurrently over mTLS 1.3 P2P seeding through their PagerCaches.
    let ids_only: Vec<BlobId> = blobs.iter().map(|(id, _)| *id).collect();
    thread::scope(|scope| {
        for worker in &workers[1..] {
            let cache = Arc::clone(&worker.cache);
            let blobs_ref = &blobs;
            let ids_ref = &ids_only;
            scope.spawn(move || {
                // Batch rarest-first prefetch into local P2P store, then verify via PagerCache.
                let fetched = worker
                    .store
                    .fetch_batch_rarest_first(ids_ref, 4)
                    .expect("worker batch fetch");
                for ((got_id, got_bytes), (exp_id, exp_bytes)) in
                    fetched.iter().zip(blobs_ref.iter())
                {
                    assert_eq!(got_id, exp_id);
                    assert_eq!(got_bytes, exp_bytes);
                    cache
                        .prefetch_range(*exp_id, 0, exp_bytes.len() as u64)
                        .expect("pager cache prefetch");
                    let disk_bytes = cache
                        .read_cached_blob(exp_id)
                        .expect("read cached blob")
                        .expect("present on disk");
                    assert_eq!(&disk_bytes, exp_bytes);
                }
            });
        }
    });

    let mut total_peer_hits = 0u64;
    let mut total_s3_hits = 0u64;
    for w in &workers {
        let snap = w.store.metrics().snapshot();
        total_peer_hits += snap.peer_hits;
        total_s3_hits += snap.s3_hits;
        assert_eq!(snap.peer_sha256_mismatches, 0);
    }

    let total_fetches = total_peer_hits + total_s3_hits;
    assert_eq!(total_fetches, (NUM_WORKERS * NUM_BLOBS) as u64);
    let offload_pct = (total_peer_hits as f64 / total_fetches as f64) * 100.0;
    assert!(
        offload_pct > 75.0,
        "expected >75% S3 offload in 1->8 fanout, got {offload_pct:.1}% (peer_hits={total_peer_hits}, s3_hits={total_s3_hits})"
    );

    // Real HTTP S3 GetObject count must also reflect >75% offload.
    let s3_gets = s3_counter.snapshot().get(S3Api::GetObject);
    assert!(
        s3_gets <= (NUM_BLOBS as u64) * 2,
        "expected MockS3 GetObject calls <= {}, got {s3_gets}",
        NUM_BLOBS * 2
    );
}

#[test]
fn byzantine_corrupt_peer_is_rejected_before_caching_quarantined_and_recovered() {
    struct CorruptSource {
        tampered: Vec<u8>,
    }
    impl ChunkSource for CorruptSource {
        fn read_blob(&self, _blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError> {
            Ok(Some(self.tampered.clone()))
        }
        fn read_chunk(
            &self,
            _blob_id: &BlobId,
            _offset: u64,
            _len: usize,
        ) -> Result<Option<(Vec<u8>, u64)>, P2pError> {
            Ok(Some((self.tampered.clone(), self.tampered.len() as u64)))
        }
    }

    let origin = Arc::new(MemoryStore::new());
    let good_bytes = deterministic_blob(0x42, 32 * 1024);
    let blob_id = hash_data(&good_bytes);
    origin.put(&blob_id, &good_bytes).expect("put origin");

    let mut tampered = good_bytes.clone();
    tampered[123] ^= 0xAA;

    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_srv = AzTrackerServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker");
    let tracker_client = Arc::new(AzTrackerClient::new(tracker_srv.local_addr()));

    // Register a corrupt peer and a healthy peer.
    let bad_seeder = ChunkSeederServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::new(CorruptSource { tampered }),
        ChunkSeederConfig::default(),
    )
    .expect("spawn bad seeder");

    let good_source = Arc::new(MemoryChunkSource::new());
    good_source.insert(blob_id, good_bytes.clone());
    let good_seeder = ChunkSeederServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::clone(&good_source) as Arc<dyn ChunkSource>,
        ChunkSeederConfig::default(),
    )
    .expect("spawn good seeder");

    // Announce ONLY the bad peer first so the fetcher is guaranteed to hit it first.
    tracker_client
        .announce(
            AZ_A,
            PeerEndpoint::new("byzantine-peer", bad_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(blob_id)],
            Duration::from_secs(60),
        )
        .expect("announce bad peer");

    let local_source = Arc::new(MemoryChunkSource::new());
    let store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new(),
        Arc::clone(&local_source) as Arc<dyn ChunkSource>,
        P2pSeedingConfig::new(AZ_A, PeerEndpoint::new("victim", "127.0.0.1:19991")),
    )
    .expect("create store");

    let got = store.get(&blob_id).expect("recover from origin");
    assert_eq!(got, good_bytes);
    assert!(store.is_peer_quarantined("byzantine-peer"));
    let snap = store.metrics().snapshot();
    assert_eq!(snap.peer_sha256_mismatches, 1);
    assert_eq!(snap.s3_hits, 1);
    // Local cache MUST hold only the authentic bytes, never the tampered bytes.
    assert_eq!(
        local_source.read_blob(&blob_id).expect("read local"),
        Some(good_bytes.clone())
    );

    // On a second blob where both bad and good peers are announced, bad peer is skipped due to
    // quarantine and the healthy peer serves it directly.
    let second_bytes = deterministic_blob(0x99, 16 * 1024);
    let second_id = hash_data(&second_bytes);
    origin.put(&second_id, &second_bytes).expect("put second");
    good_source.insert(second_id, second_bytes.clone());
    tracker_client
        .announce(
            AZ_A,
            PeerEndpoint::new("byzantine-peer", bad_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(second_id)],
            Duration::from_secs(60),
        )
        .expect("announce bad peer for second blob");
    tracker_client
        .announce(
            AZ_A,
            PeerEndpoint::new("healthy-peer", good_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(second_id)],
            Duration::from_secs(60),
        )
        .expect("announce good peer for second blob");

    let got2 = store.get(&second_id).expect("fetch from healthy peer");
    assert_eq!(got2, second_bytes);
    let snap2 = store.metrics().snapshot();
    assert_eq!(
        snap2.peer_sha256_mismatches, 1,
        "quarantined peer must not be contacted again"
    );
    assert_eq!(snap2.peer_hits, 1);
}

#[test]
fn short_timeout_s3_hedge_wins_against_stalled_peer() {
    struct StalledSource {
        delay: Duration,
    }
    impl ChunkSource for StalledSource {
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

    let mock_s3 = MockS3Server::start_with_bucket(BUCKET, false).expect("start MockS3");
    let origin = mock_s3_store(&mock_s3, Arc::new(S3RequestCounter::default()));
    let payload = deterministic_blob(0x11, 32 * 1024);
    let blob_id = hash_data(&payload);
    origin.put(&blob_id, &payload).expect("put origin");

    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_srv = AzTrackerServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker");
    let tracker_client = Arc::new(AzTrackerClient::new(tracker_srv.local_addr()));

    let stalled_seeder = ChunkSeederServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::new(StalledSource {
            delay: Duration::from_millis(450),
        }),
        ChunkSeederConfig::default(),
    )
    .expect("spawn stalled seeder");
    tracker_client
        .announce(
            AZ_A,
            PeerEndpoint::new("stalled-peer", stalled_seeder.local_addr().to_string()),
            &[ChunkKey::whole_blob(blob_id)],
            Duration::from_secs(60),
        )
        .expect("announce stalled peer");

    let store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new().with_timeout(Duration::from_secs(2)),
        Arc::new(MemoryChunkSource::new()),
        P2pSeedingConfig::new(AZ_A, PeerEndpoint::new("caller", "127.0.0.1:19992"))
            .with_hedge_timeout(Duration::from_millis(100))
            .with_peer_timeout(Duration::from_secs(2)),
    )
    .expect("create store");

    let start = Instant::now();
    let got = store.get(&blob_id).expect("hedged S3 must win");
    let elapsed = start.elapsed();

    assert_eq!(got, payload);
    assert!(
        elapsed < Duration::from_millis(350),
        "expected S3 hedge to win well under 350 ms, took {:?}",
        elapsed
    );
    let snap = store.metrics().snapshot();
    assert!(snap.s3_hedges_triggered >= 1);
    assert!(snap.s3_hedge_wins >= 1);
}

#[test]
fn cross_az_isolation_and_svid_mtls_rbac_reject_unauthorized_peers() {
    let now = now_unix_secs();
    let authority = new_authority(now);
    let untrusted_authority = new_authority(now);

    let (srv_tls, worker_cli_tls) = issue_worker_mtls(&authority, now, "worker-a");
    let (_, untrusted_cli_tls) = issue_worker_mtls(&untrusted_authority, now, "rogue-worker");

    // Issue a valid SVID from the SAME CA but with SvidRoleKind::Api (must be rejected by Worker RBAC).
    let api_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "api-0")).expect("api SVID");
    let api_leaf = authority
        .issue_leaf(&api_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue api leaf");
    let api_store = Arc::new(RotatingSvidStore::new(&api_leaf).expect("api store"));
    let api_client_tls = build_mtls_client_config(
        api_store,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]),
    )
    .expect("build api client tls");

    let source = Arc::new(MemoryChunkSource::new());
    let payload = b"secret-worker-chunk".to_vec();
    let blob_id = hash_data(&payload);
    source.insert(blob_id, payload.clone());

    let seeder = ChunkSeederServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::clone(&source) as Arc<dyn ChunkSource>,
        ChunkSeederConfig::default().with_tls_config(srv_tls),
    )
    .expect("spawn mTLS seeder");
    let addr = seeder.local_addr().to_string();

    // Valid Worker SVID succeeds.
    let valid_client = ChunkSeederClient::new()
        .with_timeout(Duration::from_secs(2))
        .with_tls_config(worker_cli_tls, p2p_server_name());
    assert_eq!(
        valid_client.get_blob(&addr, blob_id).expect("valid worker"),
        payload
    );

    // SvidRoleKind::Api is rejected at mTLS handshake / RBAC.
    let api_client = ChunkSeederClient::new()
        .with_timeout(Duration::from_secs(2))
        .with_tls_config(api_client_tls, p2p_server_name());
    assert!(
        api_client.get_blob(&addr, blob_id).is_err(),
        "SvidRoleKind::Api must be rejected"
    );

    // Untrusted CA is rejected at mTLS handshake.
    let untrusted_client = ChunkSeederClient::new()
        .with_timeout(Duration::from_secs(2))
        .with_tls_config(untrusted_cli_tls, p2p_server_name());
    assert!(
        untrusted_client.get_blob(&addr, blob_id).is_err(),
        "untrusted CA must be rejected"
    );

    // Cross-AZ isolation: peer announced in us-east-1b is invisible to us-east-1a.
    let tracker = Arc::new(AzChunkTracker::new());
    let chunk = ChunkKey::whole_blob(blob_id);
    tracker.announce(
        AZ_B,
        PeerEndpoint::new("worker-b", &addr),
        &[chunk],
        Duration::from_secs(60),
    );
    let plan_a = tracker.lookup_rarest_first(AZ_A, &[chunk], None, 8);
    assert_eq!(plan_a[0].seeder_count, 0);
    assert!(plan_a[0].peers.is_empty());

    let plan_b = tracker.lookup_rarest_first(AZ_B, &[chunk], None, 8);
    assert_eq!(plan_b[0].seeder_count, 1);
    assert_eq!(plan_b[0].peers[0].peer_id, "worker-b");
}

#[test]
fn tracker_outage_and_ttl_expiry_degrade_cleanly_to_s3() {
    let origin = Arc::new(MemoryStore::new());
    let p1 = deterministic_blob(0x21, 16 * 1024);
    let p2 = deterministic_blob(0x22, 16 * 1024);
    let id1 = hash_data(&p1);
    let id2 = hash_data(&p2);
    origin.put(&id1, &p1).expect("put p1");
    origin.put(&id2, &p2).expect("put p2");

    // 1. Tracker TTL expiry: peer expires before lookup -> falls back cleanly to S3.
    let tracker = Arc::new(AzChunkTracker::new());
    let tracker_srv = AzTrackerServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::clone(&tracker),
        AzTrackerServerConfig::default(),
    )
    .expect("spawn tracker");
    let tracker_addr = tracker_srv.local_addr();
    let tracker_client =
        Arc::new(AzTrackerClient::new(tracker_addr).with_timeout(Duration::from_millis(200)));

    tracker_client
        .announce(
            AZ_A,
            PeerEndpoint::new("ephemeral-peer", "127.0.0.1:1"),
            &[ChunkKey::whole_blob(id1)],
            Duration::from_millis(20),
        )
        .expect("announce short TTL");
    thread::sleep(Duration::from_millis(40));

    let store = P2pSeedingStore::new(
        Arc::clone(&origin),
        Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new().with_timeout(Duration::from_millis(200)),
        Arc::new(MemoryChunkSource::new()),
        P2pSeedingConfig::new(AZ_A, PeerEndpoint::new("w1", "127.0.0.1:19993")),
    )
    .expect("create store");

    assert_eq!(store.get(&id1).expect("fallback after TTL expiry"), p1);
    assert_eq!(store.metrics().snapshot().s3_hits, 1);

    // 2. Complete tracker outage: drop tracker server -> falls back cleanly to S3 with zero errors.
    drop(tracker_srv);
    assert_eq!(store.get(&id2).expect("fallback during tracker outage"), p2);
    assert_eq!(store.metrics().snapshot().s3_hits, 2);
}

#[test]
fn gossip_bloom_filter_end_to_end_fanout_and_false_positive_fallback() {
    let origin = Arc::new(MemoryStore::new());
    const NUM_BLOBS: usize = 8;
    let mut blobs = Vec::with_capacity(NUM_BLOBS);
    for i in 0..NUM_BLOBS {
        let data = deterministic_blob((i as u8).wrapping_add(0x50), 16 * 1024);
        let id = hash_data(&data);
        origin.put(&id, &data).expect("put origin");
        blobs.push((id, data));
    }

    let mesh = Arc::new(GossipBloomMesh::with_defaults(64));
    let shared_metrics = Arc::new(P2pMetrics::new());

    // Start 4 workers connected via GossipBloomDirectory.
    struct GossipWorker {
        _seeder: ChunkSeederServer,
        store: P2pSeedingStore<MemoryStore>,
    }

    let mut workers = Vec::new();
    for idx in 0..4usize {
        let name = format!("gw-{idx}");
        let source = Arc::new(MemoryChunkSource::new());
        let seeder = ChunkSeederServer::spawn_until_stopped(
            ephemeral_loopback(),
            Arc::clone(&source) as Arc<dyn ChunkSource>,
            ChunkSeederConfig::default(),
        )
        .expect("spawn gossip seeder");
        let endpoint = PeerEndpoint::new(&name, seeder.local_addr().to_string());
        mesh.register_peer(AZ_A, endpoint.clone());

        let dir = Arc::new(
            GossipBloomDirectory::new(Arc::clone(&mesh), 2)
                .with_metrics(Arc::clone(&shared_metrics)),
        );
        let store = P2pSeedingStore::new(
            Arc::clone(&origin),
            dir as Arc<dyn PeerDirectory>,
            ChunkSeederClient::new(),
            source as Arc<dyn ChunkSource>,
            P2pSeedingConfig::new(AZ_A, endpoint),
        )
        .expect("create gossip store")
        .with_metrics(Arc::clone(&shared_metrics));

        workers.push(GossipWorker {
            _seeder: seeder,
            store,
        });
    }

    // Worker 0 warms all blobs and gossips Bloom digests.
    for (id, expected) in &blobs {
        assert_eq!(&workers[0].store.get(id).expect("gw-0 get"), expected);
    }
    for _ in 0..3 {
        let _ = mesh.gossip_round(AZ_A, 2);
    }

    // Workers 1..4 fetch all blobs via gossip discovery.
    let ids: Vec<BlobId> = blobs.iter().map(|(id, _)| *id).collect();
    for worker in &workers[1..] {
        let fetched = worker
            .store
            .fetch_batch_rarest_first(&ids, 4)
            .expect("gossip batch fetch");
        assert_eq!(fetched, blobs);
    }

    let snap = shared_metrics.snapshot();
    assert!(
        snap.peer_hits >= 16,
        "expected peer hits via gossip: {snap:?}"
    );
    assert!(snap.gossip_bytes > 0);

    // Explicit false-positive fallback test: use a tiny 1-bit-per-chunk Bloom filter where
    // `may_contain` returns true for an absent chunk; fetcher must fall back to origin S3
    // and count `gossip_false_positives`.
    let fp_mesh = Arc::new(GossipBloomMesh::new(1, 1, 1));
    let fp_metrics = Arc::new(P2pMetrics::new());

    let empty_seeder = ChunkSeederServer::spawn_until_stopped(
        ephemeral_loopback(),
        Arc::new(MemoryChunkSource::new()),
        ChunkSeederConfig::default(),
    )
    .expect("spawn empty seeder");
    let peer_ep = PeerEndpoint::new("fp-peer", empty_seeder.local_addr().to_string());
    let self_ep = PeerEndpoint::new("fp-self", "127.0.0.1:19995");
    fp_mesh.register_peer(AZ_A, peer_ep.clone());
    fp_mesh.register_peer(AZ_A, self_ep.clone());

    // Saturate the tiny 64-bit filter on `fp-peer` so every unseen key triggers a false positive.
    let noise: Vec<ChunkKey> = (0..256u32)
        .map(|i| ChunkKey::whole_blob(hash_data(&i.to_le_bytes())))
        .collect();
    fp_mesh.publish_chunks(AZ_A, peer_ep, &noise);
    let _ = fp_mesh.gossip_round(AZ_A, 1);

    let fp_payload = b"recovered-after-bloom-false-positive".to_vec();
    let fp_id = hash_data(&fp_payload);
    origin.put(&fp_id, &fp_payload).expect("put fp origin");

    let fp_dir = Arc::new(
        GossipBloomDirectory::new(Arc::clone(&fp_mesh), 1).with_metrics(Arc::clone(&fp_metrics)),
    );
    let fp_store = P2pSeedingStore::new(
        Arc::clone(&origin),
        fp_dir as Arc<dyn PeerDirectory>,
        ChunkSeederClient::new(),
        Arc::new(MemoryChunkSource::new()),
        P2pSeedingConfig::new(AZ_A, self_ep),
    )
    .expect("create fp store")
    .with_metrics(Arc::clone(&fp_metrics));

    let got = fp_store
        .get(&fp_id)
        .expect("recover from S3 on Bloom false positive");
    assert_eq!(got, fp_payload);
    let fp_snap = fp_metrics.snapshot();
    assert!(
        fp_snap.gossip_false_positives >= 1,
        "expected >= 1 gossip false positive, got {fp_snap:?}"
    );
    assert_eq!(fp_snap.s3_hits, 1);
}
