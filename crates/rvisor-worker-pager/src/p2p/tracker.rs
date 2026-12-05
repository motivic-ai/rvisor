//! Ephemeral in-memory per-AZ chunk tracker, TCP/mTLS RPC server, and client.
//!
//! Zero Raft writes and zero disk persistence: peer chunk registrations expire via TTL and
//! any tracker outage degrades cleanly to direct origin S3 fetches.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, BufReader, BufWriter};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rustls_pki_types::ServerName;

use super::proto::{
    MAX_PEERS_PER_CHUNK, TrackerRequest, TrackerResponse, decode_tracker_request,
    decode_tracker_response, encode_tracker_request, encode_tracker_response,
};
use super::transport::{
    ConnPermit, accept_stream, connect_stream, read_frame, wake_connect_addr, write_frame,
};
use super::{ChunkKey, ChunkPeerPlan, P2pError, PeerEndpoint};

/// Default client I/O timeout for AZ tracker RPCs (`500 ms`).
pub const DEFAULT_TRACKER_CLIENT_TIMEOUT: Duration = Duration::from_millis(500);

/// Default server I/O timeout for AZ tracker connections (`5 s`).
pub const DEFAULT_TRACKER_SERVER_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum concurrent connections handled by [`AzTrackerServer`].
pub const DEFAULT_TRACKER_MAX_CONNS: usize = 64;

/// Summary counts for [`AzChunkTracker::stats`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrackerStats {
    pub active_peers: usize,
    pub tracked_chunks: usize,
    pub total_entries: usize,
}

impl From<TrackerStats> for (usize, usize, usize) {
    fn from(s: TrackerStats) -> Self {
        (s.active_peers, s.tracked_chunks, s.total_entries)
    }
}

#[derive(Debug)]
struct PeerRecord {
    endpoint: PeerEndpoint,
    expires_at: Instant,
    chunks: HashSet<ChunkKey>,
}

#[derive(Debug, Default)]
struct AzState {
    peers: HashMap<String, PeerRecord>,
    chunk_index: HashMap<ChunkKey, BTreeSet<String>>,
    stripe_cursor: AtomicUsize,
}

/// Ephemeral, strictly in-memory per-AZ chunk-to-peer directory.
///
/// Isolates availability zones completely and returns rarest-first, peer-striped lookup plans
/// so concurrent workers in a `1 -> N` fanout spread load evenly across active seeders.
#[derive(Debug, Default)]
pub struct AzChunkTracker {
    zones: RwLock<HashMap<String, AzState>>,
}

impl AzChunkTracker {
    /// Construct an empty [`AzChunkTracker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or refresh `peer` in `az` and announce `chunks` with liveness `ttl`.
    pub fn announce(&self, az: &str, peer: PeerEndpoint, chunks: &[ChunkKey], ttl: Duration) {
        self.announce_at(az, peer, chunks, ttl, Instant::now());
    }

    /// Deterministic variant of [`Self::announce`] using an explicit timestamp `now`.
    pub fn announce_at(
        &self,
        az: &str,
        peer: PeerEndpoint,
        chunks: &[ChunkKey],
        ttl: Duration,
        now: Instant,
    ) {
        let expires_at = now + ttl;
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let state = zones.entry(az.to_owned()).or_default();
        let peer_id = peer.peer_id.clone();

        let record = state
            .peers
            .entry(peer_id.clone())
            .or_insert_with(|| PeerRecord {
                endpoint: peer.clone(),
                expires_at,
                chunks: HashSet::new(),
            });
        record.endpoint = peer;
        record.expires_at = expires_at;

        for &chunk in chunks {
            if record.chunks.insert(chunk) {
                state
                    .chunk_index
                    .entry(chunk)
                    .or_default()
                    .insert(peer_id.clone());
            }
        }
    }

    /// Remove `chunks` from `peer_id` in `az`.
    pub fn withdraw(&self, az: &str, peer_id: &str, chunks: &[ChunkKey]) {
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let Some(state) = zones.get_mut(az) else {
            return;
        };
        let Some(record) = state.peers.get_mut(peer_id) else {
            return;
        };
        for chunk in chunks {
            if record.chunks.remove(chunk)
                && let Some(holders) = state.chunk_index.get_mut(chunk)
            {
                holders.remove(peer_id);
                if holders.is_empty() {
                    state.chunk_index.remove(chunk);
                }
            }
        }
    }

    /// Extend `peer_id`'s liveness lease in `az` by `ttl`.
    pub fn heartbeat(&self, az: &str, peer_id: &str, ttl: Duration) -> bool {
        self.heartbeat_at(az, peer_id, ttl, Instant::now())
    }

    /// Deterministic variant of [`Self::heartbeat`] using an explicit timestamp `now`.
    pub fn heartbeat_at(&self, az: &str, peer_id: &str, ttl: Duration, now: Instant) -> bool {
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let Some(state) = zones.get_mut(az) else {
            return false;
        };
        let Some(record) = state.peers.get_mut(peer_id) else {
            return false;
        };
        record.expires_at = now + ttl;
        true
    }

    /// Evict all peers whose TTL expired at or before `now`. Returns the count of evicted peers.
    pub fn evict_expired(&self, now: Instant) -> usize {
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let mut evicted = 0usize;
        for state in zones.values_mut() {
            let expired_ids: Vec<String> = state
                .peers
                .iter()
                .filter(|(_, rec)| rec.expires_at <= now)
                .map(|(id, _)| id.clone())
                .collect();
            for peer_id in expired_ids {
                if let Some(rec) = state.peers.remove(&peer_id) {
                    evicted += 1;
                    for chunk in rec.chunks {
                        if let Some(holders) = state.chunk_index.get_mut(&chunk) {
                            holders.remove(&peer_id);
                            if holders.is_empty() {
                                state.chunk_index.remove(&chunk);
                            }
                        }
                    }
                }
            }
        }
        zones.retain(|_, state| !state.peers.is_empty());
        evicted
    }

    /// Look up active peers in `az` holding `chunks`, returning a rarest-first, striped plan.
    ///
    /// Strictly isolates `az`, excludes expired peers and `exclude_peer`, and rotates candidate
    /// peer ordering per lookup + chunk index so simultaneous workers do not pile onto peer 0.
    pub fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Vec<ChunkPeerPlan> {
        self.lookup_rarest_first_at(az, chunks, exclude_peer, max_peers, Instant::now())
    }

    /// Deterministic variant of [`Self::lookup_rarest_first`] using an explicit timestamp `now`.
    pub fn lookup_rarest_first_at(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
        now: Instant,
    ) -> Vec<ChunkPeerPlan> {
        let zones = self.zones.read().unwrap_or_else(|e| e.into_inner());
        let cap = max_peers.min(MAX_PEERS_PER_CHUNK);
        let Some(state) = zones.get(az) else {
            return chunks
                .iter()
                .map(|&chunk| ChunkPeerPlan {
                    chunk,
                    seeder_count: 0,
                    peers: Vec::new(),
                })
                .collect();
        };

        let stripe = state.stripe_cursor.fetch_add(1, Ordering::Relaxed);
        let mut plans = Vec::with_capacity(chunks.len());

        for (chunk_idx, &chunk) in chunks.iter().enumerate() {
            let mut candidates: Vec<PeerEndpoint> = match state.chunk_index.get(&chunk) {
                Some(holders) => holders
                    .iter()
                    .filter(|pid| exclude_peer != Some(pid.as_str()))
                    .filter_map(|pid| {
                        let rec = state.peers.get(pid)?;
                        if rec.expires_at > now {
                            Some(rec.endpoint.clone())
                        } else {
                            None
                        }
                    })
                    .collect(),
                None => Vec::new(),
            };

            let seeder_count = candidates.len() as u32;
            if candidates.len() > 1 {
                let rot = stripe.wrapping_add(chunk_idx) % candidates.len();
                candidates.rotate_left(rot);
            }
            if candidates.len() > cap {
                candidates.truncate(cap);
            }

            plans.push(ChunkPeerPlan {
                chunk,
                seeder_count,
                peers: candidates,
            });
        }

        // Order rarest-first (ascending active seeder count).
        plans.sort_by_key(|p| p.seeder_count);
        plans
    }

    /// Return current `(active_peers, tracked_chunks, total_entries)` statistics across all AZs.
    pub fn stats(&self) -> TrackerStats {
        let zones = self.zones.read().unwrap_or_else(|e| e.into_inner());
        let mut active_peers = 0usize;
        let mut tracked_chunks = 0usize;
        let mut total_entries = 0usize;
        for state in zones.values() {
            active_peers += state.peers.len();
            tracked_chunks += state.chunk_index.len();
            total_entries += state.chunk_index.values().map(BTreeSet::len).sum::<usize>();
        }
        TrackerStats {
            active_peers,
            tracked_chunks,
            total_entries,
        }
    }
}

/// Configuration for [`AzTrackerServer`].
#[derive(Clone, Debug)]
pub struct AzTrackerServerConfig {
    pub io_timeout: Duration,
    pub max_concurrent_conns: usize,
    pub tls_config: Option<Arc<ServerConfig>>,
}

impl Default for AzTrackerServerConfig {
    fn default() -> Self {
        Self {
            io_timeout: DEFAULT_TRACKER_SERVER_TIMEOUT,
            max_concurrent_conns: DEFAULT_TRACKER_MAX_CONNS,
            tls_config: None,
        }
    }
}

impl AzTrackerServerConfig {
    /// Enable TLS 1.3 mTLS requiring a valid `SvidRoleKind::Worker` client certificate.
    pub fn with_tls_config(mut self, tls_config: Arc<ServerConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }
}

/// TCP/mTLS RPC server wrapping an ephemeral [`AzChunkTracker`].
///
/// Dropping this handle signals shutdown, wakes the accept loop, and joins all worker threads.
pub struct AzTrackerServer {
    local_addr: SocketAddr,
    tracker: Arc<AzChunkTracker>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl AzTrackerServer {
    /// Bind and spawn an [`AzTrackerServer`] on `addr`.
    pub fn spawn_until_stopped(
        addr: SocketAddr,
        tracker: Arc<AzChunkTracker>,
        config: AzTrackerServerConfig,
    ) -> Result<Self, P2pError> {
        if config.io_timeout.is_zero() {
            return Err(P2pError::InvalidConfig(
                "tracker server io_timeout must be non-zero".into(),
            ));
        }
        if config.max_concurrent_conns == 0 {
            return Err(P2pError::InvalidConfig(
                "tracker server max_concurrent_conns must be > 0".into(),
            ));
        }

        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let tracker_bg = Arc::clone(&tracker);
        let shutdown_bg = Arc::clone(&shutdown);
        let handles_bg = Arc::clone(&conn_handles);

        let accept_thread = thread::Builder::new()
            .name("rvisor-p2p-tracker-accept".into())
            .spawn(move || {
                tracker_accept_loop(
                    listener,
                    tracker_bg,
                    config,
                    shutdown_bg,
                    active_conns,
                    handles_bg,
                );
            })?;

        Ok(Self {
            local_addr,
            tracker,
            shutdown,
            accept_thread: Some(accept_thread),
            conn_handles,
        })
    }

    /// Return the bound local socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Borrow the underlying [`AzChunkTracker`].
    pub fn tracker(&self) -> &Arc<AzChunkTracker> {
        &self.tracker
    }
}

impl Drop for AzTrackerServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let wake = wake_connect_addr(self.local_addr);
        let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(200));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let handles = {
            let mut guard = self.conn_handles.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn tracker_accept_loop(
    listener: TcpListener,
    tracker: Arc<AzChunkTracker>,
    config: AzTrackerServerConfig,
    shutdown: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    loop {
        let (stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
                continue;
            }
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let Some(permit) = ConnPermit::try_acquire(&active_conns, config.max_concurrent_conns)
        else {
            drop(stream);
            continue;
        };

        let tracker_c = Arc::clone(&tracker);
        let tls_c = config.tls_config.clone();
        let timeout = config.io_timeout;

        let handle = thread::Builder::new()
            .name("rvisor-p2p-tracker-conn".into())
            .spawn(move || {
                let _permit = permit;
                let _ = handle_tracker_conn(stream, &tracker_c, timeout, tls_c.as_ref());
            });
        if let Ok(h) = handle {
            let mut guard = conn_handles.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|existing| !existing.is_finished());
            guard.push(h);
        }
    }
}

fn handle_tracker_conn(
    stream: TcpStream,
    tracker: &AzChunkTracker,
    timeout: Duration,
    tls: Option<&Arc<ServerConfig>>,
) -> Result<(), P2pError> {
    let mut server_stream = accept_stream(stream, timeout, tls)?;
    loop {
        let req_bytes = match read_frame(&mut server_stream) {
            Ok(b) => b,
            Err(P2pError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let resp = match decode_tracker_request(&req_bytes) {
            Ok(TrackerRequest::Announce {
                az,
                peer,
                chunks,
                ttl_ms,
            }) => {
                tracker.announce(&az, peer, &chunks, Duration::from_millis(ttl_ms));
                TrackerResponse::Ack
            }
            Ok(TrackerRequest::Withdraw {
                az,
                peer_id,
                chunks,
            }) => {
                tracker.withdraw(&az, &peer_id, &chunks);
                TrackerResponse::Ack
            }
            Ok(TrackerRequest::Heartbeat {
                az,
                peer_id,
                ttl_ms,
            }) => {
                tracker.heartbeat(&az, &peer_id, Duration::from_millis(ttl_ms));
                TrackerResponse::Ack
            }
            Ok(TrackerRequest::Lookup {
                az,
                chunks,
                exclude_peer,
                max_peers_per_chunk,
            }) => {
                let plan = tracker.lookup_rarest_first(
                    &az,
                    &chunks,
                    exclude_peer.as_deref(),
                    usize::from(max_peers_per_chunk),
                );
                TrackerResponse::LookupResult { plan }
            }
            Err(err) => TrackerResponse::Error(err.to_string()),
        };
        let resp_bytes = encode_tracker_response(&resp)?;
        write_frame(&mut server_stream, &resp_bytes)?;
    }
}

/// TCP/mTLS RPC client for [`AzTrackerServer`].
#[derive(Clone, Debug)]
pub struct AzTrackerClient {
    addr: SocketAddr,
    timeout: Duration,
    tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
    wire_bytes: Arc<AtomicU64>,
    rpc_count: Arc<AtomicU64>,
}

impl AzTrackerClient {
    /// Construct a new [`AzTrackerClient`] targeting `addr` with a `500 ms` timeout.
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            timeout: DEFAULT_TRACKER_CLIENT_TIMEOUT,
            tls: None,
            wire_bytes: Arc::new(AtomicU64::new(0)),
            rpc_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Override connect/read/write timeout for tracker RPCs.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Enable TLS 1.3 mTLS for tracker RPCs.
    pub fn with_tls_config(
        mut self,
        tls_config: Arc<ClientConfig>,
        server_name: ServerName<'static>,
    ) -> Self {
        self.tls = Some((tls_config, server_name));
        self
    }

    /// Target socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Total wire bytes exchanged (request + response frames) by this client.
    pub fn wire_bytes_total(&self) -> u64 {
        self.wire_bytes.load(Ordering::Relaxed)
    }

    /// Total RPC calls issued by this client.
    pub fn rpc_count(&self) -> u64 {
        self.rpc_count.load(Ordering::Relaxed)
    }

    fn call(&self, req: &TrackerRequest) -> Result<TrackerResponse, P2pError> {
        let req_bytes = encode_tracker_request(req)?;
        let mut stream = connect_stream(self.addr, self.timeout, self.tls.as_ref())?;
        {
            let mut writer = BufWriter::with_capacity(4096, &mut stream);
            write_frame(&mut writer, &req_bytes)?;
        }
        let resp_bytes = {
            let mut reader = BufReader::with_capacity(4096, &mut stream);
            read_frame(&mut reader)?
        };
        self.rpc_count.fetch_add(1, Ordering::Relaxed);
        self.wire_bytes.fetch_add(
            (req_bytes.len() + resp_bytes.len() + 8) as u64,
            Ordering::Relaxed,
        );
        let resp = decode_tracker_response(&resp_bytes)?;
        if let TrackerResponse::Error(msg) = resp {
            return Err(P2pError::Remote(msg));
        }
        Ok(resp)
    }

    /// Announce held chunks for `peer` in `az`.
    pub fn announce(
        &self,
        az: &str,
        peer: PeerEndpoint,
        chunks: Vec<ChunkKey>,
        ttl: Duration,
    ) -> Result<(), P2pError> {
        let req = TrackerRequest::Announce {
            az: az.to_owned(),
            peer,
            chunks,
            ttl_ms: ttl.as_millis() as u64,
        };
        match self.call(&req)? {
            TrackerResponse::Ack => Ok(()),
            other => Err(P2pError::Protocol(format!(
                "unexpected response to Announce: {other:?}"
            ))),
        }
    }

    /// Withdraw evicted chunks for `peer_id` in `az`.
    pub fn withdraw(&self, az: &str, peer_id: &str, chunks: Vec<ChunkKey>) -> Result<(), P2pError> {
        let req = TrackerRequest::Withdraw {
            az: az.to_owned(),
            peer_id: peer_id.to_owned(),
            chunks,
        };
        match self.call(&req)? {
            TrackerResponse::Ack => Ok(()),
            other => Err(P2pError::Protocol(format!(
                "unexpected response to Withdraw: {other:?}"
            ))),
        }
    }

    /// Refresh TTL lease for `peer_id` in `az`.
    pub fn heartbeat(&self, az: &str, peer_id: &str, ttl: Duration) -> Result<(), P2pError> {
        let req = TrackerRequest::Heartbeat {
            az: az.to_owned(),
            peer_id: peer_id.to_owned(),
            ttl_ms: ttl.as_millis() as u64,
        };
        match self.call(&req)? {
            TrackerResponse::Ack => Ok(()),
            other => Err(P2pError::Protocol(format!(
                "unexpected response to Heartbeat: {other:?}"
            ))),
        }
    }

    /// Look up active peers for `chunks` in `az`, ordered rarest-first.
    pub fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: Vec<ChunkKey>,
        exclude_peer: Option<String>,
        max_peers_per_chunk: u16,
    ) -> Result<Vec<ChunkPeerPlan>, P2pError> {
        let req = TrackerRequest::Lookup {
            az: az.to_owned(),
            chunks,
            exclude_peer,
            max_peers_per_chunk,
        };
        match self.call(&req)? {
            TrackerResponse::LookupResult { plan } => Ok(plan),
            other => Err(P2pError::Protocol(format!(
                "unexpected response to Lookup: {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
#[path = "tracker_test.rs"]
mod tests;
