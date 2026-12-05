//! Local-AZ P2P chunk seeder server, client, cache adapters, and SHA-256 verification.
//!
//! Serves already-cached blobs and fetch-unit ranges directly over TCP or TLS 1.3 SVID mTLS
//! without ever triggering upstream S3 fetches on cache misses.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustls::{ClientConfig, ServerConfig};
use rustls_pki_types::ServerName;
use rvisor_blob::{BlobClass, BlobId, hash_data, hash_index, hex_decode_32, sha256_hex};

use crate::cache::PagerCache;

use super::proto::{
    ChunkRequest, ChunkResponse, decode_chunk_request, decode_chunk_response, encode_chunk_request,
    encode_chunk_response,
};
use super::transport::{
    ConnPermit, accept_stream, connect_stream, read_frame, wake_connect_addr, write_frame,
};
use super::{ChunkKey, P2pError};

/// Default client I/O timeout for peer chunk fetches (`500 ms`).
pub const DEFAULT_SEEDER_CLIENT_TIMEOUT: Duration = Duration::from_millis(500);

/// Default server I/O timeout for peer chunk connections (`5 s`).
pub const DEFAULT_SEEDER_SERVER_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum concurrent peer connections handled by [`ChunkSeederServer`].
pub const DEFAULT_SEEDER_MAX_CONNS: usize = 64;

/// Verify that `bytes` hashes to content-addressed `expected` [`BlobId`] under its [`BlobClass`].
///
/// Must be called on all bytes received from untrusted peers BEFORE writing to any local cache
/// or announcing the chunk to downstream workers.
pub fn verify_blob_bytes(expected: &BlobId, bytes: &[u8]) -> Result<(), P2pError> {
    let actual = match expected.tag.class() {
        BlobClass::Data => hash_data(bytes),
        BlobClass::Index => hash_index(bytes),
    };
    if actual != *expected {
        return Err(P2pError::DigestMismatch {
            expected: *expected,
            actual,
        });
    }
    Ok(())
}

/// Verify that raw `bytes` has exact SHA-256 digest `expected`.
pub fn verify_chunk_sha256(expected: &[u8; 32], bytes: &[u8]) -> Result<(), P2pError> {
    let actual = hex_decode_32(&sha256_hex(bytes))
        .expect("sha256_hex always produces 64 lowercase hex characters");
    if actual != *expected {
        return Err(P2pError::ChunkDigestMismatch {
            expected: *expected,
            actual,
        });
    }
    Ok(())
}

/// Read-only local cache source served by [`ChunkSeederServer`].
///
/// Implementations MUST only serve already-cached local bytes and NEVER trigger upstream S3
/// fetches on a cache miss (returning `Ok(None)` instead).
pub trait ChunkSource: Send + Sync {
    /// Read the full cached bytes of `blob_id`, or `Ok(None)` if not completely cached locally.
    fn read_blob(&self, blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError>;

    /// Read `[offset, offset + len)` of `blob_id` from local cache, returning `(bytes, total_len)`
    /// or `Ok(None)` if not locally present.
    fn read_chunk(
        &self,
        blob_id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, P2pError>;

    /// Optionally insert verified whole-blob bytes into this local source so downstream peers can
    /// fetch them. Read-only sources (such as [`PagerCacheChunkSource`], which observes files
    /// committed by [`PagerCache`]) leave this as a no-op.
    fn insert_blob(&self, _blob_id: BlobId, _bytes: Vec<u8>) -> Result<(), P2pError> {
        Ok(())
    }
}

/// [`ChunkSource`] backed by a live [`PagerCache`].
///
/// Uses [`PagerCache::read_cached_blob`] and [`PagerCache::read_cached_range`] so peer requests
/// never pin jobs, never charge tenant budgets, and never trigger upstream S3 fetches.
#[derive(Clone, Debug)]
pub struct PagerCacheChunkSource {
    cache: Arc<PagerCache>,
}

impl PagerCacheChunkSource {
    /// Wrap `cache` as a non-fetching [`ChunkSource`].
    pub fn new(cache: Arc<PagerCache>) -> Self {
        Self { cache }
    }

    /// Borrow the underlying [`PagerCache`].
    pub fn cache(&self) -> &Arc<PagerCache> {
        &self.cache
    }
}

impl ChunkSource for PagerCacheChunkSource {
    fn read_blob(&self, blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError> {
        self.cache
            .read_cached_blob(blob_id)
            .map_err(|e| P2pError::Io(io::Error::other(e.to_string())))
    }

    fn read_chunk(
        &self,
        blob_id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, P2pError> {
        self.cache
            .read_cached_range(blob_id, offset, len)
            .map_err(|e| P2pError::Io(io::Error::other(e.to_string())))
    }
}

/// Thread-safe in-memory [`ChunkSource`] for benchmarks, unit tests, and ephemeral RAM seeding.
#[derive(Debug, Default)]
pub struct MemoryChunkSource {
    blobs: RwLock<HashMap<BlobId, Vec<u8>>>,
}

impl MemoryChunkSource {
    /// Construct an empty [`MemoryChunkSource`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace `blob_id` with `bytes`.
    pub fn insert(&self, blob_id: BlobId, bytes: Vec<u8>) {
        self.blobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(blob_id, bytes);
    }

    /// Remove `blob_id` from memory, returning its previous bytes if present.
    pub fn remove(&self, blob_id: &BlobId) -> Option<Vec<u8>> {
        self.blobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(blob_id)
    }

    /// Return `true` if `blob_id` is stored in memory.
    pub fn contains(&self, blob_id: &BlobId) -> bool {
        self.blobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(blob_id)
    }

    /// Number of blobs currently stored in memory.
    pub fn len(&self) -> usize {
        self.blobs.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Return `true` when no blobs are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ChunkSource for MemoryChunkSource {
    fn read_blob(&self, blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError> {
        Ok(self
            .blobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(blob_id)
            .cloned())
    }

    fn read_chunk(
        &self,
        blob_id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, P2pError> {
        let guard = self.blobs.read().unwrap_or_else(|e| e.into_inner());
        let Some(data) = guard.get(blob_id) else {
            return Ok(None);
        };
        let total_len = data.len() as u64;
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| P2pError::Protocol("chunk range overflow".into()))?;
        if end > total_len {
            return Err(P2pError::Protocol(format!(
                "chunk range [{offset}, {end}) exceeds blob length {total_len}"
            )));
        }
        let start = usize::try_from(offset)
            .map_err(|_| P2pError::Protocol("chunk offset exceeds usize".into()))?;
        let end_usize = usize::try_from(end)
            .map_err(|_| P2pError::Protocol("chunk end exceeds usize".into()))?;
        Ok(Some((data[start..end_usize].to_vec(), total_len)))
    }

    fn insert_blob(&self, blob_id: BlobId, bytes: Vec<u8>) -> Result<(), P2pError> {
        self.insert(blob_id, bytes);
        Ok(())
    }
}

/// Configuration for [`ChunkSeederServer`].
#[derive(Clone, Debug)]
pub struct ChunkSeederConfig {
    pub io_timeout: Duration,
    pub max_concurrent_conns: usize,
    pub tls_config: Option<Arc<ServerConfig>>,
}

impl Default for ChunkSeederConfig {
    fn default() -> Self {
        Self {
            io_timeout: DEFAULT_SEEDER_SERVER_TIMEOUT,
            max_concurrent_conns: DEFAULT_SEEDER_MAX_CONNS,
            tls_config: None,
        }
    }
}

impl ChunkSeederConfig {
    /// Enable TLS 1.3 mTLS requiring a valid `SvidRoleKind::Worker` client certificate.
    pub fn with_tls_config(mut self, tls_config: Arc<ServerConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }

    /// Override per-connection handshake/read/write timeout.
    pub fn with_io_timeout(mut self, io_timeout: Duration) -> Self {
        self.io_timeout = io_timeout;
        self
    }

    /// Override maximum concurrent peer connections.
    pub fn with_max_concurrent_conns(mut self, max_concurrent_conns: usize) -> Self {
        self.max_concurrent_conns = max_concurrent_conns;
        self
    }
}

/// TCP / TLS 1.3 mTLS peer chunk server backed by a [`ChunkSource`].
///
/// Dropping this handle signals shutdown, wakes the accept loop, and joins all connection threads.
pub struct ChunkSeederServer {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    requests_served: Arc<AtomicU64>,
    bytes_served: Arc<AtomicU64>,
}

impl ChunkSeederServer {
    /// Bind and spawn a [`ChunkSeederServer`] on `addr`.
    pub fn spawn_until_stopped(
        addr: SocketAddr,
        source: Arc<dyn ChunkSource>,
        config: ChunkSeederConfig,
    ) -> Result<Self, P2pError> {
        if config.io_timeout.is_zero() {
            return Err(P2pError::InvalidConfig(
                "seeder server io_timeout must be non-zero".into(),
            ));
        }
        if config.max_concurrent_conns == 0 {
            return Err(P2pError::InvalidConfig(
                "seeder server max_concurrent_conns must be > 0".into(),
            ));
        }

        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let requests_served = Arc::new(AtomicU64::new(0));
        let bytes_served = Arc::new(AtomicU64::new(0));

        let shutdown_bg = Arc::clone(&shutdown);
        let handles_bg = Arc::clone(&conn_handles);
        let reqs_bg = Arc::clone(&requests_served);
        let bytes_bg = Arc::clone(&bytes_served);

        let accept_thread = thread::Builder::new()
            .name("rvisor-p2p-seeder-accept".into())
            .spawn(move || {
                seeder_accept_loop(
                    listener,
                    source,
                    config,
                    shutdown_bg,
                    active_conns,
                    handles_bg,
                    reqs_bg,
                    bytes_bg,
                );
            })?;

        Ok(Self {
            local_addr,
            shutdown,
            accept_thread: Some(accept_thread),
            conn_handles,
            requests_served,
            bytes_served,
        })
    }

    /// Return the bound local socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Total chunk/blob requests served with data by this server.
    pub fn requests_served(&self) -> u64 {
        self.requests_served.load(Ordering::Relaxed)
    }

    /// Total payload bytes served by this server.
    pub fn bytes_served(&self) -> u64 {
        self.bytes_served.load(Ordering::Relaxed)
    }
}

impl Drop for ChunkSeederServer {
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

#[allow(clippy::too_many_arguments)]
fn seeder_accept_loop(
    listener: TcpListener,
    source: Arc<dyn ChunkSource>,
    config: ChunkSeederConfig,
    shutdown: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    requests_served: Arc<AtomicU64>,
    bytes_served: Arc<AtomicU64>,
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

        let source_c = Arc::clone(&source);
        let tls_c = config.tls_config.clone();
        let timeout = config.io_timeout;
        let reqs_c = Arc::clone(&requests_served);
        let bytes_c = Arc::clone(&bytes_served);

        let handle = thread::Builder::new()
            .name("rvisor-p2p-seeder-conn".into())
            .spawn(move || {
                let _permit = permit;
                let _ = handle_seeder_conn(
                    stream,
                    source_c.as_ref(),
                    timeout,
                    tls_c.as_ref(),
                    &reqs_c,
                    &bytes_c,
                );
            });
        if let Ok(h) = handle {
            let mut guard = conn_handles.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|existing| !existing.is_finished());
            guard.push(h);
        }
    }
}

fn handle_seeder_conn(
    stream: TcpStream,
    source: &dyn ChunkSource,
    timeout: Duration,
    tls: Option<&Arc<ServerConfig>>,
    requests_served: &AtomicU64,
    bytes_served: &AtomicU64,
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
        let resp = match decode_chunk_request(&req_bytes) {
            Ok(ChunkRequest::GetBlob { blob_id }) => match source.read_blob(&blob_id) {
                Ok(Some(bytes)) => {
                    let total_len = bytes.len() as u64;
                    requests_served.fetch_add(1, Ordering::Relaxed);
                    bytes_served.fetch_add(total_len, Ordering::Relaxed);
                    ChunkResponse::Data { bytes, total_len }
                }
                Ok(None) => ChunkResponse::NotFound,
                Err(err) => ChunkResponse::Error(err.to_string()),
            },
            Ok(ChunkRequest::GetChunk {
                blob_id,
                unit_idx: _,
                offset,
                len,
            }) => match source.read_chunk(&blob_id, offset, len as usize) {
                Ok(Some((bytes, total_len))) => {
                    requests_served.fetch_add(1, Ordering::Relaxed);
                    bytes_served.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    ChunkResponse::Data { bytes, total_len }
                }
                Ok(None) => ChunkResponse::NotFound,
                Err(err) => ChunkResponse::Error(err.to_string()),
            },
            Err(err) => ChunkResponse::Error(err.to_string()),
        };
        let resp_bytes = encode_chunk_response(&resp)?;
        write_frame(&mut server_stream, &resp_bytes)?;
    }
}

fn resolve_peer_addr(peer_addr: &str) -> Result<SocketAddr, P2pError> {
    if let Ok(sa) = peer_addr.parse::<SocketAddr>() {
        return Ok(sa);
    }
    peer_addr.to_socket_addrs()?.next().ok_or_else(|| {
        P2pError::InvalidConfig(format!("could not resolve peer addr {peer_addr:?}"))
    })
}

/// TCP / TLS 1.3 mTLS client for fetching verified blobs and chunks from [`ChunkSeederServer`].
#[derive(Clone, Debug)]
pub struct ChunkSeederClient {
    timeout: Duration,
    tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
}

impl Default for ChunkSeederClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkSeederClient {
    /// Construct a new [`ChunkSeederClient`] with default `500 ms` timeout and plain TCP.
    pub fn new() -> Self {
        Self {
            timeout: DEFAULT_SEEDER_CLIENT_TIMEOUT,
            tls: None,
        }
    }

    /// Override connect/read/write timeout for peer chunk fetches.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Enable TLS 1.3 mTLS for peer chunk fetches.
    pub fn with_tls_config(
        mut self,
        tls_config: Arc<ClientConfig>,
        server_name: ServerName<'static>,
    ) -> Self {
        self.tls = Some((tls_config, server_name));
        self
    }

    /// Configured default I/O timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    fn call(
        &self,
        peer_addr: &str,
        req: &ChunkRequest,
        timeout: Duration,
    ) -> Result<ChunkResponse, P2pError> {
        let addr = resolve_peer_addr(peer_addr)?;
        let req_bytes = encode_chunk_request(req)?;
        let mut stream = connect_stream(addr, timeout, self.tls.as_ref())?;
        {
            let mut writer = BufWriter::with_capacity(4096, &mut stream);
            write_frame(&mut writer, &req_bytes)?;
        }
        let resp_bytes = {
            let mut reader = BufReader::with_capacity(64 * 1024, &mut stream);
            read_frame(&mut reader)?
        };
        decode_chunk_response(&resp_bytes)
    }

    /// Fetch and cryptographically verify a full blob from `peer_addr` using the default timeout.
    pub fn get_blob(&self, peer_addr: &str, blob_id: BlobId) -> Result<Vec<u8>, P2pError> {
        self.get_blob_with_timeout(peer_addr, blob_id, self.timeout)
    }

    /// Fetch and cryptographically verify a full blob from `peer_addr` with an explicit `timeout`.
    pub fn get_blob_with_timeout(
        &self,
        peer_addr: &str,
        blob_id: BlobId,
        timeout: Duration,
    ) -> Result<Vec<u8>, P2pError> {
        match self.call(peer_addr, &ChunkRequest::GetBlob { blob_id }, timeout)? {
            ChunkResponse::Data { bytes, .. } => {
                verify_blob_bytes(&blob_id, &bytes)?;
                Ok(bytes)
            }
            ChunkResponse::NotFound => Err(P2pError::NotFound(ChunkKey::whole_blob(blob_id))),
            ChunkResponse::Error(msg) => Err(P2pError::Remote(msg)),
        }
    }

    /// Fetch a byte range `[offset, offset + len)` of `blob_id` from `peer_addr` using the default
    /// timeout. Callers must verify the returned bytes against the blob's leaf digest or
    /// [`verify_chunk_sha256`] before caching.
    pub fn get_chunk(
        &self,
        peer_addr: &str,
        blob_id: BlobId,
        unit_idx: u32,
        offset: u64,
        len: u32,
    ) -> Result<(Vec<u8>, u64), P2pError> {
        self.get_chunk_with_timeout(peer_addr, blob_id, unit_idx, offset, len, self.timeout)
    }

    /// Fetch a byte range `[offset, offset + len)` of `blob_id` from `peer_addr` with an explicit
    /// `timeout`.
    pub fn get_chunk_with_timeout(
        &self,
        peer_addr: &str,
        blob_id: BlobId,
        unit_idx: u32,
        offset: u64,
        len: u32,
        timeout: Duration,
    ) -> Result<(Vec<u8>, u64), P2pError> {
        let req = ChunkRequest::GetChunk {
            blob_id,
            unit_idx,
            offset,
            len,
        };
        match self.call(peer_addr, &req, timeout)? {
            ChunkResponse::Data { bytes, total_len } => Ok((bytes, total_len)),
            ChunkResponse::NotFound => Err(P2pError::NotFound(ChunkKey::new(blob_id, unit_idx))),
            ChunkResponse::Error(msg) => Err(P2pError::Remote(msg)),
        }
    }
}

#[cfg(test)]
#[path = "seeder_test.rs"]
mod tests;
