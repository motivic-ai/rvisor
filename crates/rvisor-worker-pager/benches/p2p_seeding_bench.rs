#![forbid(unsafe_code)]

//! Intra-AZ P2P chunk seeding benchmark comparing:
//! 1. **Direct-S3** (baseline, every worker pulls directly from origin S3)
//! 2. **Centralized AZ Tracker** (`AzTrackerServer` + `AzTrackerClient` + `ChunkSeederServer`)
//! 3. **Gossip Bloom Filter** (`GossipBloomMesh` + `GossipBloomDirectory` + `ChunkSeederServer`)
//!
//! Run locally:
//! ```sh
//! cargo bench -p rvisor-worker-pager --bench p2p_seeding_bench
//! ```
//!
//! Configurable environment variables:
//! - `RVISOR_P2P_WORKERS` (default `"1,4,8,16,32"`)
//! - `RVISOR_P2P_CHUNKS` (default `32`)
//! - `RVISOR_P2P_CHUNK_BYTES` (default `262144`)
//! - `RVISOR_P2P_S3_LATENCY_MS` (default `25`)
//! - `RVISOR_P2P_S3_BANDWIDTH_MBPS` (default `1000`)
//! - `RVISOR_P2P_HEDGE_MS` (default `120`)
//! - `RVISOR_P2P_CONCURRENCY` (default `4`)
//!
//! Optional AWS multi-host mode:
//! - `RVISOR_P2P_AWS_ROLE` (`"tracker"` or `"worker"`)
//! - `RVISOR_P2P_TRACKER_ADDR` (`host:port`)
//! - `RVISOR_P2P_BIND_ADDR` (`host:port`)
//! - `RVISOR_P2P_S3_ENDPOINT` (`http(s)://...`)
//! - `RVISOR_P2P_AZ` (default `"us-east-1a"`)

use std::collections::HashMap;
use std::env;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, S3Config, S3Store, hash_data,
};
use rvisor_worker_pager::{
    AzChunkTracker, AzTrackerClient, AzTrackerServer, AzTrackerServerConfig, ChunkSeederClient,
    ChunkSeederConfig, ChunkSeederServer, ChunkSource, DirectS3Directory, GossipBloomDirectory,
    GossipBloomMesh, MemoryChunkSource, P2pMetrics, P2pSeedingConfig, P2pSeedingStore,
    PeerDirectory, PeerEndpoint,
};

struct BenchConfig {
    worker_counts: Vec<usize>,
    num_chunks: usize,
    chunk_bytes: usize,
    s3_latency_ms: u64,
    s3_bandwidth_mbps: u64,
    hedge_ms: u64,
    concurrency: usize,
    az: String,
}

impl BenchConfig {
    fn from_env() -> Self {
        let worker_counts = env::var("RVISOR_P2P_WORKERS")
            .ok()
            .map(|s| {
                s.split(',')
                    .filter_map(|p| p.trim().parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![1, 4, 8, 16, 32]);

        Self {
            worker_counts,
            num_chunks: env_usize("RVISOR_P2P_CHUNKS", 32),
            chunk_bytes: env_usize("RVISOR_P2P_CHUNK_BYTES", 256 * 1024),
            s3_latency_ms: env_u64("RVISOR_P2P_S3_LATENCY_MS", 25),
            s3_bandwidth_mbps: env_u64("RVISOR_P2P_S3_BANDWIDTH_MBPS", 1000),
            hedge_ms: env_u64("RVISOR_P2P_HEDGE_MS", 120),
            concurrency: env_usize("RVISOR_P2P_CONCURRENCY", 4),
            az: env::var("RVISOR_P2P_AZ").unwrap_or_else(|_| "us-east-1a".to_owned()),
        }
    }
}

fn env_usize(key: &str, default: usize) -> usize {
    env::var(key)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn ephemeral_loopback() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

/// Realistic bandwidth- and latency-shaped origin S3 simulator.
struct OriginS3Simulator {
    blobs: RwLock<HashMap<BlobId, Vec<u8>>>,
    base_latency: Duration,
    bytes_per_sec: f64,
    next_slot: Mutex<Instant>,
    s3_reqs: AtomicU64,
    s3_bytes: AtomicU64,
}

impl OriginS3Simulator {
    fn new(base_latency_ms: u64, bandwidth_mbps: u64) -> Self {
        let bytes_per_sec = ((bandwidth_mbps.max(1) as f64) * 1_000_000.0) / 8.0;
        Self {
            blobs: RwLock::new(HashMap::new()),
            base_latency: Duration::from_millis(base_latency_ms),
            bytes_per_sec,
            next_slot: Mutex::new(Instant::now()),
            s3_reqs: AtomicU64::new(0),
            s3_bytes: AtomicU64::new(0),
        }
    }

    fn seed(&self, id: BlobId, data: Vec<u8>) {
        self.blobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, data);
    }

    fn reset_counters(&self) {
        self.s3_reqs.store(0, Ordering::Relaxed);
        self.s3_bytes.store(0, Ordering::Relaxed);
        *self.next_slot.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn reqs(&self) -> u64 {
        self.s3_reqs.load(Ordering::Relaxed)
    }

    fn bytes(&self) -> u64 {
        self.s3_bytes.load(Ordering::Relaxed)
    }

    fn pace(&self, len: usize) {
        let xfer_secs = (len as f64) / self.bytes_per_sec;
        let xfer_dur = Duration::from_secs_f64(xfer_secs);
        let ready_at = {
            let mut slot = self.next_slot.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let start = if *slot > now { *slot } else { now };
            let finish = start + xfer_dur;
            *slot = finish;
            finish + self.base_latency
        };
        let now = Instant::now();
        if ready_at > now {
            thread::sleep(ready_at - now);
        }
    }
}

impl BlobStore for OriginS3Simulator {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.seed(*id, data.to_vec());
        Ok(BlobMeta {
            size: data.len() as u64,
            last_written_unix_ms: 0,
            version_id: None,
        })
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let data = self
            .blobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or(BlobError::NotFound(*id))?;
        self.s3_reqs.fetch_add(1, Ordering::Relaxed);
        self.s3_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.pace(data.len());
        Ok(data)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let full = self.get(id)?;
        let start = offset as usize;
        let end = start.saturating_add(len);
        if end > full.len() {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: full.len() as u64,
            });
        }
        Ok(full[start..end].to_vec())
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        Ok(self
            .blobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|d| BlobMeta {
                size: d.len() as u64,
                last_written_unix_ms: 0,
                version_id: None,
            }))
    }

    fn delete(&self, id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
        Ok(self
            .blobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .is_some())
    }

    fn list(&self, _class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        Ok(self
            .blobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(id, d)| {
                (
                    *id,
                    BlobMeta {
                        size: d.len() as u64,
                        last_written_unix_ms: 0,
                        version_id: None,
                    },
                )
            })
            .collect())
    }
}

#[derive(Copy, Clone, Debug)]
enum Strategy {
    DirectS3,
    AzTracker,
    GossipBloom,
}

impl Strategy {
    fn label(self) -> &'static str {
        match self {
            Self::DirectS3 => "direct-s3",
            Self::AzTracker => "az-tracker",
            Self::GossipBloom => "gossip-bloom",
        }
    }
}

struct BenchRow {
    strategy: &'static str,
    workers: usize,
    wall_ms: f64,
    p50_ms: f64,
    p99_ms: f64,
    s3_reqs: u64,
    s3_mib: f64,
    peer_mib: f64,
    offload_pct: f64,
    ctrl_kib: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn run_local_case(
    cfg: &BenchConfig,
    origin: &Arc<OriginS3Simulator>,
    chunk_ids: &[BlobId],
    strategy: Strategy,
    n_workers: usize,
) -> BenchRow {
    origin.reset_counters();

    let tracker_server = match strategy {
        Strategy::AzTracker => Some(
            AzTrackerServer::spawn_until_stopped(
                ephemeral_loopback(),
                Arc::new(AzChunkTracker::new()),
                AzTrackerServerConfig::default(),
            )
            .expect("spawn AzTrackerServer"),
        ),
        _ => None,
    };

    let gossip_mesh = match strategy {
        Strategy::GossipBloom => Some(Arc::new(GossipBloomMesh::with_defaults(
            cfg.num_chunks.max(32),
        ))),
        _ => None,
    };

    struct Node {
        _seeder: ChunkSeederServer,
        store: P2pSeedingStore<OriginS3Simulator>,
        tracker_client: Option<Arc<AzTrackerClient>>,
    }

    let mut nodes = Vec::with_capacity(n_workers);
    for idx in 0..n_workers {
        let name = format!("bench-w{idx}");
        let source = Arc::new(MemoryChunkSource::new());
        let seeder = ChunkSeederServer::spawn_until_stopped(
            ephemeral_loopback(),
            Arc::clone(&source) as Arc<dyn ChunkSource>,
            ChunkSeederConfig::default().with_max_concurrent_conns(128),
        )
        .expect("spawn ChunkSeederServer");
        let endpoint = PeerEndpoint::new(&name, seeder.local_addr().to_string());

        let metrics = Arc::new(P2pMetrics::new());
        let (directory, tracker_client): (Arc<dyn PeerDirectory>, Option<Arc<AzTrackerClient>>) =
            match strategy {
                Strategy::DirectS3 => (Arc::new(DirectS3Directory), None),
                Strategy::AzTracker => {
                    let tc = Arc::new(
                        AzTrackerClient::new(
                            tracker_server
                                .as_ref()
                                .expect("tracker server")
                                .local_addr(),
                        )
                        .with_timeout(Duration::from_secs(2)),
                    );
                    (Arc::clone(&tc) as Arc<dyn PeerDirectory>, Some(tc))
                }
                Strategy::GossipBloom => {
                    let mesh = Arc::clone(gossip_mesh.as_ref().expect("gossip mesh"));
                    mesh.register_peer(&cfg.az, endpoint.clone());
                    let dir = Arc::new(
                        GossipBloomDirectory::new(mesh, 3).with_metrics(Arc::clone(&metrics)),
                    );
                    (dir as Arc<dyn PeerDirectory>, None)
                }
            };

        let store = P2pSeedingStore::new(
            Arc::clone(origin),
            directory,
            ChunkSeederClient::new().with_timeout(Duration::from_secs(2)),
            source as Arc<dyn ChunkSource>,
            P2pSeedingConfig::new(&cfg.az, endpoint)
                .with_hedge_timeout(Duration::from_millis(cfg.hedge_ms))
                .with_peer_timeout(Duration::from_secs(2)),
        )
        .expect("create P2pSeedingStore")
        .with_metrics(metrics);

        nodes.push(Node {
            _seeder: seeder,
            store,
            tracker_client,
        });
    }

    let barrier = Arc::new(Barrier::new(n_workers));
    let worker_latencies = Mutex::new(Vec::<f64>::with_capacity(n_workers));

    let wall_start = Instant::now();
    thread::scope(|scope| {
        for (idx, node) in nodes.iter().enumerate() {
            let b = Arc::clone(&barrier);
            let lats = &worker_latencies;
            scope.spawn(move || {
                // Rotate chunk order per worker to maximize rarest-first swarm diversity.
                let mut rotated = chunk_ids.to_vec();
                if !rotated.is_empty() {
                    let shift = idx % rotated.len();
                    rotated.rotate_left(shift);
                }
                b.wait();
                let t0 = Instant::now();
                let fetched = node
                    .store
                    .fetch_batch_rarest_first(&rotated, cfg.concurrency)
                    .expect("fetch_batch_rarest_first");
                assert_eq!(fetched.len(), chunk_ids.len());
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                lats.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(elapsed_ms);
            });
        }
    });
    let wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;

    let mut lats = worker_latencies
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    lats.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = percentile(&lats, 0.50);
    let p99_ms = percentile(&lats, 0.99);

    let s3_reqs = origin.reqs();
    let s3_bytes = origin.bytes();
    let mut peer_bytes = 0u64;
    let mut ctrl_bytes = 0u64;
    for node in &nodes {
        let snap = node.store.metrics().snapshot();
        peer_bytes += snap.peer_bytes;
        if let Some(tc) = &node.tracker_client {
            ctrl_bytes += tc.wire_bytes_total();
        }
    }
    if let Some(mesh) = &gossip_mesh {
        ctrl_bytes += mesh.total_gossip_bytes();
    }

    let total_data = (s3_bytes + peer_bytes) as f64;
    let offload_pct = if total_data > 0.0 {
        (peer_bytes as f64 / total_data) * 100.0
    } else {
        0.0
    };

    BenchRow {
        strategy: strategy.label(),
        workers: n_workers,
        wall_ms,
        p50_ms,
        p99_ms,
        s3_reqs,
        s3_mib: s3_bytes as f64 / (1024.0 * 1024.0),
        peer_mib: peer_bytes as f64 / (1024.0 * 1024.0),
        offload_pct,
        ctrl_kib: ctrl_bytes as f64 / 1024.0,
    }
}

fn run_aws_role(role: &str, cfg: &BenchConfig) {
    let bind_addr: SocketAddr = env::var("RVISOR_P2P_BIND_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:19100".to_owned())
        .parse()
        .expect("valid RVISOR_P2P_BIND_ADDR");

    match role {
        "tracker" => {
            let server = AzTrackerServer::spawn_until_stopped(
                bind_addr,
                Arc::new(AzChunkTracker::new()),
                AzTrackerServerConfig::default(),
            )
            .expect("spawn AWS AzTrackerServer");
            let duration_secs = env_u64("RVISOR_P2P_DURATION_SECS", 300);
            println!(
                "aws-tracker listening on {} (az={}, duration={}s)",
                server.local_addr(),
                cfg.az,
                duration_secs
            );
            thread::sleep(Duration::from_secs(duration_secs));
        }
        "worker" => {
            let tracker_addr: SocketAddr = env::var("RVISOR_P2P_TRACKER_ADDR")
                .expect("RVISOR_P2P_TRACKER_ADDR required for aws worker role")
                .parse()
                .expect("valid RVISOR_P2P_TRACKER_ADDR");
            let endpoint = env::var("RVISOR_P2P_S3_ENDPOINT")
                .expect("RVISOR_P2P_S3_ENDPOINT required for aws worker role");
            let bucket =
                env::var("RVISOR_P2P_S3_BUCKET").unwrap_or_else(|_| "rvisor-bench".to_owned());
            let region =
                env::var("RVISOR_P2P_S3_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
            let ak = env::var("AWS_ACCESS_KEY_ID").unwrap_or_else(|_| "bench-ak".to_owned());
            let sk = env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_else(|_| "bench-sk".to_owned());
            let peer_id = env::var("RVISOR_P2P_PEER_ID")
                .unwrap_or_else(|_| format!("aws-worker-{}", std::process::id()));

            let origin = Arc::new(
                S3Store::new(S3Config::new(endpoint, region, bucket, ak, sk))
                    .expect("create S3Store"),
            );
            let source = Arc::new(MemoryChunkSource::new());
            let seeder = ChunkSeederServer::spawn_until_stopped(
                bind_addr,
                Arc::clone(&source) as Arc<dyn ChunkSource>,
                ChunkSeederConfig::default(),
            )
            .expect("spawn AWS ChunkSeederServer");
            let announce_addr = env::var("RVISOR_P2P_ADVERTISE_ADDR")
                .unwrap_or_else(|_| seeder.local_addr().to_string());

            let tracker_client = Arc::new(AzTrackerClient::new(tracker_addr));
            let store = P2pSeedingStore::new(
                origin,
                Arc::clone(&tracker_client) as Arc<dyn PeerDirectory>,
                ChunkSeederClient::new(),
                source as Arc<dyn ChunkSource>,
                P2pSeedingConfig::new(&cfg.az, PeerEndpoint::new(&peer_id, announce_addr))
                    .with_hedge_timeout(Duration::from_millis(cfg.hedge_ms)),
            )
            .expect("create AWS P2pSeedingStore");

            let ids: Vec<BlobId> = (0..cfg.num_chunks)
                .map(|i| {
                    let payload = vec![(i as u8).wrapping_mul(13); cfg.chunk_bytes];
                    hash_data(&payload)
                })
                .collect();

            let t0 = Instant::now();
            let fetched = store
                .fetch_batch_rarest_first(&ids, cfg.concurrency)
                .expect("aws batch fetch");
            let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let snap = store.metrics().snapshot();
            let total = (snap.s3_bytes + snap.peer_bytes) as f64;
            let offload_pct = if total > 0.0 {
                (snap.peer_bytes as f64 / total) * 100.0
            } else {
                0.0
            };
            println!(
                "aws-worker peer={} chunks={} wall_ms={:.1} s3_hits={} peer_hits={} offload={:.1}% ctrl_KiB={:.1}",
                peer_id,
                fetched.len(),
                wall_ms,
                snap.s3_hits,
                snap.peer_hits,
                offload_pct,
                tracker_client.wire_bytes_total() as f64 / 1024.0
            );
        }
        other => {
            panic!("unsupported RVISOR_P2P_AWS_ROLE={other:?} (expected 'tracker' or 'worker')")
        }
    }
}

fn main() {
    let cfg = BenchConfig::from_env();
    if let Ok(role) = env::var("RVISOR_P2P_AWS_ROLE") {
        run_aws_role(&role, &cfg);
        return;
    }

    let origin = Arc::new(OriginS3Simulator::new(
        cfg.s3_latency_ms,
        cfg.s3_bandwidth_mbps,
    ));
    let mut chunk_ids = Vec::with_capacity(cfg.num_chunks);
    for i in 0..cfg.num_chunks {
        let mut data = vec![0u8; cfg.chunk_bytes];
        let seed = (i as u8).wrapping_mul(37).wrapping_add(1);
        for (pos, b) in data.iter_mut().enumerate() {
            *b = seed.wrapping_add((pos & 0xFF) as u8);
        }
        let id = hash_data(&data);
        origin.seed(id, data);
        chunk_ids.push(id);
    }

    println!(
        "rvisor P2P seeding benchmark: chunks={} x {} KiB ({:.1} MiB image) | S3 latency={} ms, bw={} Mbps | hedge={} ms | conc={}",
        cfg.num_chunks,
        cfg.chunk_bytes / 1024,
        (cfg.num_chunks * cfg.chunk_bytes) as f64 / (1024.0 * 1024.0),
        cfg.s3_latency_ms,
        cfg.s3_bandwidth_mbps,
        cfg.hedge_ms,
        cfg.concurrency,
    );
    println!(
        "{:<13} | {:>3} | {:>8} | {:>8} | {:>8} | {:>7} | {:>7} | {:>8} | {:>9} | {:>8}",
        "strategy",
        "N",
        "wall_ms",
        "p50_ms",
        "p99_ms",
        "s3_reqs",
        "s3_MiB",
        "peer_MiB",
        "offload_%",
        "ctrl_KiB"
    );
    println!("{}", "-".repeat(104));

    for &n in &cfg.worker_counts {
        for strategy in [
            Strategy::DirectS3,
            Strategy::AzTracker,
            Strategy::GossipBloom,
        ] {
            let row = run_local_case(&cfg, &origin, &chunk_ids, strategy, n);
            println!(
                "{:<13} | {:>3} | {:>8.1} | {:>8.1} | {:>8.1} | {:>7} | {:>7.2} | {:>8.2} | {:>8.1}% | {:>8.1}",
                row.strategy,
                row.workers,
                row.wall_ms,
                row.p50_ms,
                row.p99_ms,
                row.s3_reqs,
                row.s3_mib,
                row.peer_mib,
                row.offload_pct,
                row.ctrl_kib,
            );
        }
    }
}
