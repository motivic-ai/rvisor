//! P2P peer directory trait, hedged S3 fallback fetcher, and [`BlobStore`] wrapper
//! (`P2pSeedingStore`).
//!
//! On cache miss, [`P2pSeedingStore`] queries the configured [`PeerDirectory`] for active
//! same-AZ seeders, fetches chunks over [`ChunkSeederClient`] with strict SHA-256 verification
//! before caching, quarantines corrupt peers, and fires a hedged origin S3 request if peer
//! fetch does not complete within `hedge_timeout` (default `120 ms`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LeafManifest};

use crate::cache::PagerBlobStore;

use super::gossip::GossipBloomDirectory;
use super::seeder::{ChunkSeederClient, ChunkSource};
use super::tracker::AzTrackerClient;
use super::{ChunkKey, ChunkPeerPlan, P2pError, P2pMetrics, PeerEndpoint};

/// Default hedged S3 timeout (`120 ms`, within the `100–150 ms` target window).
pub const DEFAULT_HEDGE_TIMEOUT: Duration = Duration::from_millis(120);

/// Maximum allowed hedged S3 timeout (`5 s`).
pub const MAX_HEDGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-peer chunk fetch timeout (`500 ms`).
pub const DEFAULT_PEER_TIMEOUT: Duration = Duration::from_millis(500);

/// Default maximum candidate peers tried per chunk before falling back to origin S3.
pub const DEFAULT_MAX_PEER_ATTEMPTS: usize = 3;

/// Default peer chunk announcement TTL (`60 s`).
pub const DEFAULT_ANNOUNCE_TTL: Duration = Duration::from_secs(60);

/// Default quarantine duration for a peer that served corrupted bytes (`30 s`).
pub const DEFAULT_QUARANTINE_DURATION: Duration = Duration::from_secs(30);

/// Abstraction over intra-AZ peer discovery strategies (centralized AZ tracker, gossip Bloom
/// filter mesh, or direct-S3 baseline).
pub trait PeerDirectory: Send + Sync {
    /// Look up active same-AZ peers holding `chunks`, ordered rarest-first.
    fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Result<Vec<ChunkPeerPlan>, P2pError>;

    /// Announce that `peer` in `az` now holds `chunks` with liveness `ttl`.
    fn announce(
        &self,
        az: &str,
        peer: PeerEndpoint,
        chunks: &[ChunkKey],
        ttl: Duration,
    ) -> Result<(), P2pError>;

    /// Withdraw evicted or dropped `chunks` for `peer_id` in `az`.
    fn withdraw(&self, az: &str, peer_id: &str, chunks: &[ChunkKey]) -> Result<(), P2pError> {
        let _ = (az, peer_id, chunks);
        Ok(())
    }

    /// Return `true` if membership answers are probabilistic (for example Bloom filters), so
    /// peer `NotFound` responses are counted as `gossip_false_positives`.
    fn is_probabilistic(&self) -> bool {
        false
    }
}

impl<T: PeerDirectory + ?Sized> PeerDirectory for Arc<T> {
    fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Result<Vec<ChunkPeerPlan>, P2pError> {
        (**self).lookup_rarest_first(az, chunks, exclude_peer, max_peers)
    }

    fn announce(
        &self,
        az: &str,
        peer: PeerEndpoint,
        chunks: &[ChunkKey],
        ttl: Duration,
    ) -> Result<(), P2pError> {
        (**self).announce(az, peer, chunks, ttl)
    }

    fn withdraw(&self, az: &str, peer_id: &str, chunks: &[ChunkKey]) -> Result<(), P2pError> {
        (**self).withdraw(az, peer_id, chunks)
    }

    fn is_probabilistic(&self) -> bool {
        (**self).is_probabilistic()
    }
}

impl PeerDirectory for AzTrackerClient {
    fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Result<Vec<ChunkPeerPlan>, P2pError> {
        let cap = u16::try_from(max_peers).unwrap_or(u16::MAX);
        AzTrackerClient::lookup_rarest_first(
            self,
            az,
            chunks.to_vec(),
            exclude_peer.map(str::to_owned),
            cap,
        )
    }

    fn announce(
        &self,
        az: &str,
        peer: PeerEndpoint,
        chunks: &[ChunkKey],
        ttl: Duration,
    ) -> Result<(), P2pError> {
        AzTrackerClient::announce(self, az, peer, chunks.to_vec(), ttl)
    }

    fn withdraw(&self, az: &str, peer_id: &str, chunks: &[ChunkKey]) -> Result<(), P2pError> {
        AzTrackerClient::withdraw(self, az, peer_id, chunks.to_vec())
    }
}

impl PeerDirectory for GossipBloomDirectory {
    fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Result<Vec<ChunkPeerPlan>, P2pError> {
        Ok(self.lookup_chunks(az, chunks, exclude_peer, max_peers))
    }

    fn announce(
        &self,
        az: &str,
        peer: PeerEndpoint,
        chunks: &[ChunkKey],
        _ttl: Duration,
    ) -> Result<(), P2pError> {
        self.announce_chunks(az, peer, chunks);
        Ok(())
    }

    fn is_probabilistic(&self) -> bool {
        true
    }
}

/// No-op [`PeerDirectory`] baseline that always returns zero peers so every miss hits origin S3.
#[derive(Copy, Clone, Debug, Default)]
pub struct DirectS3Directory;

impl PeerDirectory for DirectS3Directory {
    fn lookup_rarest_first(
        &self,
        _az: &str,
        chunks: &[ChunkKey],
        _exclude_peer: Option<&str>,
        _max_peers: usize,
    ) -> Result<Vec<ChunkPeerPlan>, P2pError> {
        Ok(chunks
            .iter()
            .map(|&chunk| ChunkPeerPlan {
                chunk,
                seeder_count: 0,
                peers: Vec::new(),
            })
            .collect())
    }

    fn announce(
        &self,
        _az: &str,
        _peer: PeerEndpoint,
        _chunks: &[ChunkKey],
        _ttl: Duration,
    ) -> Result<(), P2pError> {
        Ok(())
    }
}

/// Configuration for [`P2pSeedingStore`].
#[derive(Clone, Debug)]
pub struct P2pSeedingConfig {
    /// Local availability zone identifier (for example `"us-east-1a"`).
    pub az: String,
    /// This worker's own seeder identity and reachable address.
    pub self_endpoint: PeerEndpoint,
    /// Timeout before firing a hedged origin S3 request in parallel with peer fetch.
    pub hedge_timeout: Duration,
    /// Per-peer connect/read/write timeout.
    pub peer_timeout: Duration,
    /// Maximum distinct candidate peers attempted per chunk.
    pub max_peer_attempts: usize,
    /// TTL for chunk announcements sent to the [`PeerDirectory`].
    pub announce_ttl: Duration,
    /// Duration to quarantine a peer after a SHA-256 verification failure.
    pub quarantine_duration: Duration,
}

impl P2pSeedingConfig {
    /// Construct a [`P2pSeedingConfig`] for `az` and `self_endpoint` using default timeouts.
    pub fn new(az: impl Into<String>, self_endpoint: PeerEndpoint) -> Self {
        Self {
            az: az.into(),
            self_endpoint,
            hedge_timeout: DEFAULT_HEDGE_TIMEOUT,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
            max_peer_attempts: DEFAULT_MAX_PEER_ATTEMPTS,
            announce_ttl: DEFAULT_ANNOUNCE_TTL,
            quarantine_duration: DEFAULT_QUARANTINE_DURATION,
        }
    }

    /// Override the hedged S3 timeout.
    pub fn with_hedge_timeout(mut self, hedge_timeout: Duration) -> Self {
        self.hedge_timeout = hedge_timeout;
        self
    }

    /// Override the per-peer I/O timeout.
    pub fn with_peer_timeout(mut self, peer_timeout: Duration) -> Self {
        self.peer_timeout = peer_timeout;
        self
    }

    /// Override the maximum candidate peers attempted per chunk.
    pub fn with_max_peer_attempts(mut self, max_peer_attempts: usize) -> Self {
        self.max_peer_attempts = max_peer_attempts;
        self
    }

    /// Override the announcement TTL.
    pub fn with_announce_ttl(mut self, announce_ttl: Duration) -> Self {
        self.announce_ttl = announce_ttl;
        self
    }

    /// Override the corrupt-peer quarantine duration.
    pub fn with_quarantine_duration(mut self, quarantine_duration: Duration) -> Self {
        self.quarantine_duration = quarantine_duration;
        self
    }

    /// Validate configuration bounds.
    pub fn validate(&self) -> Result<(), P2pError> {
        if self.az.is_empty() {
            return Err(P2pError::InvalidConfig("p2p az must not be empty".into()));
        }
        if self.self_endpoint.peer_id.is_empty() {
            return Err(P2pError::InvalidConfig(
                "p2p self_endpoint.peer_id must not be empty".into(),
            ));
        }
        if self.self_endpoint.addr.is_empty() {
            return Err(P2pError::InvalidConfig(
                "p2p self_endpoint.addr must not be empty".into(),
            ));
        }
        if self.hedge_timeout.is_zero() || self.hedge_timeout > MAX_HEDGE_TIMEOUT {
            return Err(P2pError::InvalidConfig(format!(
                "p2p hedge_timeout {:?} must be in (0, {:?}]",
                self.hedge_timeout, MAX_HEDGE_TIMEOUT
            )));
        }
        if self.peer_timeout.is_zero() {
            return Err(P2pError::InvalidConfig(
                "p2p peer_timeout must be non-zero".into(),
            ));
        }
        if self.max_peer_attempts == 0 {
            return Err(P2pError::InvalidConfig(
                "p2p max_peer_attempts must be > 0".into(),
            ));
        }
        if self.announce_ttl.is_zero() {
            return Err(P2pError::InvalidConfig(
                "p2p announce_ttl must be non-zero".into(),
            ));
        }
        Ok(())
    }
}

enum RaceOutcome {
    PeerHit(Vec<u8>),
    PeerExhausted,
    S3Done(Result<Vec<u8>, BlobError>),
}

/// [`BlobStore`] wrapper that accelerates cold-boot / fanout reads via intra-AZ P2P chunk seeding
/// with strict SHA-256 verification and short-timeout hedged S3 fallback.
pub struct P2pSeedingStore<S: BlobStore + Send + Sync + 'static> {
    origin: Arc<S>,
    directory: Arc<dyn PeerDirectory>,
    seeder_client: ChunkSeederClient,
    local_source: Arc<dyn ChunkSource>,
    config: P2pSeedingConfig,
    metrics: Arc<P2pMetrics>,
    quarantine: Arc<Mutex<HashMap<String, Instant>>>,
}

impl<S: BlobStore + Send + Sync + 'static> P2pSeedingStore<S> {
    /// Construct a new [`P2pSeedingStore`].
    pub fn new(
        origin: Arc<S>,
        directory: Arc<dyn PeerDirectory>,
        seeder_client: ChunkSeederClient,
        local_source: Arc<dyn ChunkSource>,
        config: P2pSeedingConfig,
    ) -> Result<Self, P2pError> {
        config.validate()?;
        Ok(Self {
            origin,
            directory,
            seeder_client,
            local_source,
            config,
            metrics: Arc::new(P2pMetrics::new()),
            quarantine: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Replace the metrics handle with a caller-owned shared [`P2pMetrics`].
    pub fn with_metrics(mut self, metrics: Arc<P2pMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Borrow the [`P2pMetrics`] handle.
    pub fn metrics(&self) -> &Arc<P2pMetrics> {
        &self.metrics
    }

    /// Borrow the [`P2pSeedingConfig`].
    pub fn config(&self) -> &P2pSeedingConfig {
        &self.config
    }

    /// Borrow the origin [`BlobStore`].
    pub fn origin(&self) -> &Arc<S> {
        &self.origin
    }

    /// Return `true` if `peer_id` is currently quarantined due to a recent SHA-256 mismatch.
    pub fn is_peer_quarantined(&self, peer_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.quarantine.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(peer_id) {
            Some(&until) if until > now => true,
            Some(_) => {
                guard.remove(peer_id);
                false
            }
            None => false,
        }
    }

    /// Manually quarantine `peer_id` for `config.quarantine_duration`.
    pub fn quarantine_peer(&self, peer_id: &str) {
        quarantine_peer_map(&self.quarantine, peer_id, self.config.quarantine_duration);
    }

    /// Best-effort announce a locally cached `blob_id` to the [`PeerDirectory`].
    pub fn announce_local_blob(&self, blob_id: BlobId) {
        self.announce_local_blobs(&[blob_id]);
    }

    /// Best-effort announce a batch of locally cached blobs to the [`PeerDirectory`].
    pub fn announce_local_blobs(&self, blob_ids: &[BlobId]) {
        if blob_ids.is_empty() {
            return;
        }
        let chunks: Vec<ChunkKey> = blob_ids.iter().copied().map(ChunkKey::whole_blob).collect();
        self.metrics.tracker_rpcs.fetch_add(1, Ordering::Relaxed);
        let _ = self.directory.announce(
            &self.config.az,
            self.config.self_endpoint.clone(),
            &chunks,
            self.config.announce_ttl,
        );
    }

    fn filter_candidates(&self, peers: Vec<PeerEndpoint>) -> Vec<PeerEndpoint> {
        let now = Instant::now();
        let mut guard = self.quarantine.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, &mut until| until > now);
        peers
            .into_iter()
            .filter(|p| {
                p.peer_id != self.config.self_endpoint.peer_id && !guard.contains_key(&p.peer_id)
            })
            .take(self.config.max_peer_attempts)
            .collect()
    }

    fn lookup_single_best_effort(&self, blob_id: BlobId) -> Vec<PeerEndpoint> {
        self.metrics.tracker_rpcs.fetch_add(1, Ordering::Relaxed);
        match self.directory.lookup_rarest_first(
            &self.config.az,
            &[ChunkKey::whole_blob(blob_id)],
            Some(&self.config.self_endpoint.peer_id),
            self.config.max_peer_attempts,
        ) {
            Ok(mut plans) => plans.pop().map(|p| p.peers).unwrap_or_default(),
            // Tracker outage or transient RPC failure degrades cleanly to origin S3.
            Err(_) => Vec::new(),
        }
    }

    fn cache_and_announce(&self, id: BlobId, bytes: &[u8]) {
        let _ = self.local_source.insert_blob(id, bytes.to_vec());
        self.announce_local_blob(id);
    }

    fn fetch_from_origin(&self, id: &BlobId) -> Result<Vec<u8>, P2pError> {
        let bytes = self.origin.get(id)?;
        self.metrics.s3_hits.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .s3_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        self.cache_and_announce(*id, &bytes);
        Ok(bytes)
    }

    fn fetch_blob_with_peers(
        &self,
        id: &BlobId,
        raw_peers: Vec<PeerEndpoint>,
    ) -> Result<Vec<u8>, P2pError> {
        // 1. Local cache fast path (zero network I/O).
        if let Some(local) = self.local_source.read_blob(id)? {
            return Ok(local);
        }

        // 2. Filter out self and quarantined peers.
        let candidates = self.filter_candidates(raw_peers);
        if candidates.is_empty() {
            return self.fetch_from_origin(id);
        }

        // 3. Attempt peer fetch asynchronously and arm hedged S3 fallback after `hedge_timeout`.
        let (tx, rx) = mpsc::channel::<RaceOutcome>();
        let peer_tx = tx.clone();
        let client = self.seeder_client.clone();
        let metrics = Arc::clone(&self.metrics);
        let quarantine = Arc::clone(&self.quarantine);
        let peer_timeout = self.config.peer_timeout;
        let quarantine_dur = self.config.quarantine_duration;
        let is_probabilistic = self.directory.is_probabilistic();
        let blob_id = *id;

        let _ = thread::Builder::new()
            .name("rvisor-p2p-peer-fetch".into())
            .spawn(move || {
                for peer in candidates {
                    match client.get_blob_with_timeout(&peer.addr, blob_id, peer_timeout) {
                        Ok(bytes) => {
                            let _ = peer_tx.send(RaceOutcome::PeerHit(bytes));
                            return;
                        }
                        Err(P2pError::DigestMismatch { .. })
                        | Err(P2pError::ChunkDigestMismatch { .. }) => {
                            metrics
                                .peer_sha256_mismatches
                                .fetch_add(1, Ordering::Relaxed);
                            quarantine_peer_map(&quarantine, &peer.peer_id, quarantine_dur);
                        }
                        Err(P2pError::NotFound(_)) => {
                            if is_probabilistic {
                                metrics
                                    .gossip_false_positives
                                    .fetch_add(1, Ordering::Relaxed);
                            } else {
                                metrics.peer_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(P2pError::Timeout(_)) => {
                            metrics.peer_timeouts.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            metrics.peer_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                let _ = peer_tx.send(RaceOutcome::PeerExhausted);
            });

        match rx.recv_timeout(self.config.hedge_timeout) {
            Ok(RaceOutcome::PeerHit(bytes)) => {
                self.metrics.peer_hits.fetch_add(1, Ordering::Relaxed);
                self.metrics
                    .peer_bytes
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                self.cache_and_announce(blob_id, &bytes);
                return Ok(bytes);
            }
            Ok(RaceOutcome::PeerExhausted) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return self.fetch_from_origin(id);
            }
            Ok(RaceOutcome::S3Done(_)) => unreachable!("S3 hedge not yet spawned"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        // Peer did not finish within `hedge_timeout`: launch hedged S3 fetch in parallel.
        self.metrics
            .s3_hedges_triggered
            .fetch_add(1, Ordering::Relaxed);
        let origin = Arc::clone(&self.origin);
        let s3_tx = tx;
        let _ = thread::Builder::new()
            .name("rvisor-p2p-s3-hedge".into())
            .spawn(move || {
                let res = origin.get(&blob_id);
                let _ = s3_tx.send(RaceOutcome::S3Done(res));
            });

        let mut peer_done = false;
        let mut s3_err: Option<BlobError> = None;

        while let Ok(outcome) = rx.recv() {
            match outcome {
                RaceOutcome::PeerHit(bytes) => {
                    self.metrics.peer_hits.fetch_add(1, Ordering::Relaxed);
                    self.metrics
                        .peer_bytes
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    self.cache_and_announce(blob_id, &bytes);
                    return Ok(bytes);
                }
                RaceOutcome::S3Done(Ok(bytes)) => {
                    self.metrics.s3_hits.fetch_add(1, Ordering::Relaxed);
                    self.metrics.s3_hedge_wins.fetch_add(1, Ordering::Relaxed);
                    self.metrics
                        .s3_bytes
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    self.cache_and_announce(blob_id, &bytes);
                    return Ok(bytes);
                }
                RaceOutcome::PeerExhausted => {
                    peer_done = true;
                    if let Some(err) = s3_err.take() {
                        return Err(P2pError::Blob(err));
                    }
                }
                RaceOutcome::S3Done(Err(err)) => {
                    if peer_done {
                        return Err(P2pError::Blob(err));
                    }
                    s3_err = Some(err);
                }
            }
        }

        Err(match s3_err {
            Some(err) => P2pError::Blob(err),
            None => P2pError::Timeout("both peer fetch and hedged S3 fetch terminated".into()),
        })
    }

    /// Fetch a batch of blobs using a single rarest-first [`PeerDirectory`] lookup and bounded
    /// worker concurrency, with hedged S3 fallback and immediate peer re-announcement.
    ///
    /// Returns `(BlobId, Vec<u8>)` pairs in the same order as `ids` while scheduling network
    /// fetches rarest-first.
    pub fn fetch_batch_rarest_first(
        &self,
        ids: &[BlobId],
        concurrency: usize,
    ) -> Result<Vec<(BlobId, Vec<u8>)>, P2pError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let keys: Vec<ChunkKey> = ids.iter().copied().map(ChunkKey::whole_blob).collect();
        self.metrics.tracker_rpcs.fetch_add(1, Ordering::Relaxed);
        let plans = match self.directory.lookup_rarest_first(
            &self.config.az,
            &keys,
            Some(&self.config.self_endpoint.peer_id),
            self.config.max_peer_attempts,
        ) {
            Ok(p) => p,
            Err(_) => keys
                .iter()
                .map(|&chunk| ChunkPeerPlan {
                    chunk,
                    seeder_count: 0,
                    peers: Vec::new(),
                })
                .collect(),
        };

        // Map each BlobId to all original output indices (handles duplicate IDs cleanly).
        let mut id_to_indices: HashMap<BlobId, Vec<usize>> = HashMap::with_capacity(ids.len());
        for (idx, &id) in ids.iter().enumerate() {
            id_to_indices.entry(id).or_default().push(idx);
        }

        // Build deduplicated worklist in rarest-first order from `plans`.
        let mut work: Vec<(BlobId, Vec<PeerEndpoint>)> = Vec::with_capacity(id_to_indices.len());
        let mut seen = HashMap::with_capacity(id_to_indices.len());
        for plan in plans {
            let id = plan.chunk.blob_id;
            if id_to_indices.contains_key(&id) && seen.insert(id, ()).is_none() {
                work.push((id, plan.peers));
            }
        }
        // Include any requested ID omitted by a directory implementation.
        for &id in ids {
            if seen.insert(id, ()).is_none() {
                work.push((id, Vec::new()));
            }
        }

        let worker_count = concurrency.max(1).min(work.len());
        let cursor = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<Vec<u8>>>> = Mutex::new(vec![None; ids.len()]);
        let first_err: Mutex<Option<P2pError>> = Mutex::new(None);

        thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        if first_err
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_some()
                        {
                            break;
                        }
                        let idx = cursor.fetch_add(1, Ordering::Relaxed);
                        if idx >= work.len() {
                            break;
                        }
                        let (blob_id, peers) = &work[idx];
                        let effective_peers = if peers.is_empty() {
                            self.lookup_single_best_effort(*blob_id)
                        } else {
                            peers.clone()
                        };
                        match self.fetch_blob_with_peers(blob_id, effective_peers) {
                            Ok(bytes) => {
                                if let Some(out_indices) = id_to_indices.get(blob_id) {
                                    let mut guard =
                                        results.lock().unwrap_or_else(|e| e.into_inner());
                                    for (pos, &out_idx) in out_indices.iter().enumerate() {
                                        if pos + 1 == out_indices.len() {
                                            guard[out_idx] = Some(bytes);
                                            break;
                                        }
                                        guard[out_idx] = Some(bytes.clone());
                                    }
                                }
                            }
                            Err(err) => {
                                let mut err_guard =
                                    first_err.lock().unwrap_or_else(|e| e.into_inner());
                                if err_guard.is_none() {
                                    *err_guard = Some(err);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }

        let raw_results = results.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(ids.len());
        for (&id, maybe_bytes) in ids.iter().zip(raw_results) {
            let bytes = maybe_bytes.ok_or_else(|| P2pError::NotFound(ChunkKey::whole_blob(id)))?;
            out.push((id, bytes));
        }
        Ok(out)
    }
}

fn quarantine_peer_map(map: &Mutex<HashMap<String, Instant>>, peer_id: &str, duration: Duration) {
    if duration.is_zero() {
        return;
    }
    let until = Instant::now() + duration;
    map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(peer_id.to_owned(), until);
}

impl<S: BlobStore + Send + Sync + 'static> BlobStore for P2pSeedingStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let meta = self.origin.put(id, data)?;
        self.cache_and_announce(*id, data);
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        if let Some(local) = self
            .local_source
            .read_blob(id)
            .map_err(P2pError::into_blob_error)?
        {
            return Ok(local);
        }
        let peers = self.lookup_single_best_effort(*id);
        self.fetch_blob_with_peers(id, peers)
            .map_err(P2pError::into_blob_error)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        if let Ok(Some((bytes, _))) = self.local_source.read_chunk(id, offset, len) {
            return Ok(bytes);
        }
        let full = self.get(id)?;
        let total = full.len() as u64;
        let len_u64 = len as u64;
        let end =
            offset
                .checked_add(len_u64)
                .filter(|&e| e <= total)
                .ok_or(BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })?;
        let start = usize::try_from(offset).map_err(|_| BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        })?;
        let end_usize = usize::try_from(end).map_err(|_| BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        })?;
        Ok(full[start..end_usize].to_vec())
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        if let Ok(Some((_, total_len))) = self.local_source.read_chunk(id, 0, 0) {
            return Ok(Some(BlobMeta {
                size: total_len,
                last_written_unix_ms: 0,
                version_id: None,
            }));
        }
        self.origin.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.origin.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.origin.list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.origin.store_leaf_manifest(id, manifest)
    }
}

impl<S: BlobStore + Send + Sync + 'static> PagerBlobStore for P2pSeedingStore<S> {}

#[cfg(test)]
#[path = "fetcher_test.rs"]
mod tests;
