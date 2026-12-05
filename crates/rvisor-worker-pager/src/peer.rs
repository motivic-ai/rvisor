//! Uncached live-migration peer range registry (`PeerServe`, `PeerPull`, `PeerRelease`)
//! and cross-worker TCP dirty-extent streaming (`PeerStreamServer`, `PeerStreamClient`).
//!
//! Live-migration source sandboxes expose frozen memory extents as memfds under a `transfer_key`,
//! and target sandboxes pull ranges directly into their own destination memfds without caching
//! bytes on disk or in the shared blob cache.
//!
//! Every `PeerPull` and remote `RVPM` stream enforces tenant isolation and streams through a
//! bounded private copy buffer via `pread(2)` / `pwrite(2)` so neither side can cause `SIGBUS`
//! or cross-tenant reads.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_protocol::{JobId, ProjectId};
use rvisor_ring::MemfdRegion;

use crate::error::{ErrorCode, PagerError};

/// Maximum copy chunk size (256 KiB) per `pread` / `pwrite` iteration during `PeerPull`
/// and remote TCP peer streaming.
const PEER_COPY_CHUNK: usize = 256 * 1024;

/// Magic bytes at the start of every RVisor Peer Migration (`RVPM`) wire frame.
pub const PEER_STREAM_MAGIC: [u8; 4] = *b"RVPM";

/// Current `RVPM` wire protocol version.
pub const PEER_STREAM_VERSION: u16 = 1;

/// Maximum UTF-8 byte length of a remote peer `transfer_key`.
pub const MAX_TRANSFER_KEY_LEN: usize = 256;

/// Maximum number of dirty extent ranges permitted in a single `OP_PULL_RANGES` RPC.
pub const MAX_RANGES_PER_PULL: usize = 8192;

/// Maximum total payload bytes permitted in a single `OP_PULL_RANGES` RPC (256 MiB).
pub const MAX_BYTES_PER_PULL: u64 = 256 * 1024 * 1024;

/// Default socket connect/read/write timeout for peer streaming.
pub const DEFAULT_PEER_STREAM_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum number of concurrent connections served by [`PeerStreamServer`].
pub const DEFAULT_MAX_CONCURRENT_CONNS: usize = 32;

/// Maximum error message byte length carried in an `RVPM` error response.
const MAX_ERROR_MSG_LEN: usize = 1024;

const OP_PULL_RANGES: u16 = 1;
const OP_RELEASE: u16 = 2;

const STATUS_OK: u16 = 0;

/// 256-bit bearer token authenticating cross-worker peer extent streaming.
///
/// Equality is always constant-time and [`fmt::Debug`] redacts the token bytes so
/// secrets never leak into logs.
#[derive(Clone, Copy)]
pub struct PeerTransferToken(pub [u8; 32]);

impl PeerTransferToken {
    /// Construct a new [`PeerTransferToken`] from 32 secret bytes.
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrow the underlying 32-byte secret.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Constant-time equality over all 32 bytes (never short-circuits).
    #[inline(never)]
    pub fn ct_eq(&self, other: &Self) -> bool {
        let mut diff: u8 = 0;
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    /// Returns `true` if all 32 bytes are zero (evaluated across all bytes).
    #[inline(never)]
    pub fn is_zero(&self) -> bool {
        let mut acc: u8 = 0;
        for &b in &self.0 {
            acc |= b;
        }
        acc == 0
    }
}

impl PartialEq for PeerTransferToken {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other)
    }
}

impl Eq for PeerTransferToken {}

impl fmt::Debug for PeerTransferToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PeerTransferToken(<redacted>)")
    }
}

/// A single dirty memory extent to stream from a source memfd into a destination memfd.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirtyExtentRange {
    pub src_offset: u64,
    pub dst_offset: u64,
    pub len: u64,
}

impl DirtyExtentRange {
    /// Construct a dirty extent range mapping `src_offset..src_offset + len` to
    /// `dst_offset..dst_offset + len`.
    pub const fn new(src_offset: u64, dst_offset: u64, len: u64) -> Self {
        Self {
            src_offset,
            dst_offset,
            len,
        }
    }

    /// Convenience constructor when source and destination offsets are identical.
    pub const fn same_offset(offset: u64, len: u64) -> Self {
        Self {
            src_offset: offset,
            dst_offset: offset,
            len,
        }
    }
}

/// Summary statistics returned by [`PeerStreamClient::pull_ranges_into_memfd`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerTransferStats {
    pub ranges_transferred: usize,
    pub bytes_transferred: u64,
    pub elapsed: Duration,
}

#[derive(Debug)]
struct PeerEntry {
    owner_job: JobId,
    tenant_id: ProjectId,
    auth_token: Option<PeerTransferToken>,
    region: MemfdRegion,
    total_len: u64,
}

/// Thread-safe registry of live-migration peer transfers (strictly uncached).
#[derive(Debug, Default)]
pub struct PeerRegistry {
    entries: RwLock<HashMap<String, Arc<PeerEntry>>>,
}

impl PeerRegistry {
    /// Construct an empty [`PeerRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `fd` as a local-only source memory region served under `transfer_key`.
    ///
    /// Local-only entries carry no remote bearer token and can never be pulled over TCP
    /// via [`PeerStreamServer`].
    pub fn serve(
        &self,
        owner_job: JobId,
        tenant_id: ProjectId,
        transfer_key: String,
        fd: OwnedFd,
        total_len: u64,
    ) -> Result<(), PagerError> {
        if transfer_key.is_empty() {
            return Err(PagerError::InvalidRequest(
                "peer transfer_key must not be empty".into(),
            ));
        }
        let region = MemfdRegion::from_fd(fd)?;
        let actual_len = region.len()? as u64;
        if actual_len < total_len {
            return Err(PagerError::OutOfBounds {
                offset: 0,
                len: total_len,
                total: actual_len,
            });
        }

        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&transfer_key)
            && existing.tenant_id != tenant_id
        {
            return Err(PagerError::Unauthorized(format!(
                "peer transfer_key {transfer_key:?} is owned by another tenant"
            )));
        }
        guard.insert(
            transfer_key,
            Arc::new(PeerEntry {
                owner_job,
                tenant_id,
                auth_token: None,
                region,
                total_len,
            }),
        );
        Ok(())
    }

    /// Register `fd` as a remotely streamable source memory region served under `transfer_key`
    /// and authenticated by `auth_token`.
    pub fn serve_remote(
        &self,
        owner_job: JobId,
        tenant_id: ProjectId,
        transfer_key: String,
        auth_token: PeerTransferToken,
        fd: OwnedFd,
        total_len: u64,
    ) -> Result<(), PagerError> {
        validate_transfer_key(&transfer_key)?;
        if auth_token.is_zero() {
            return Err(PagerError::InvalidRequest(
                "peer transfer auth_token must not be all zeros".into(),
            ));
        }
        let region = MemfdRegion::from_fd(fd)?;
        let actual_len = region.len()? as u64;
        if actual_len < total_len {
            return Err(PagerError::OutOfBounds {
                offset: 0,
                len: total_len,
                total: actual_len,
            });
        }

        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&transfer_key)
            && existing.tenant_id != tenant_id
        {
            return Err(PagerError::Unauthorized(format!(
                "peer transfer_key {transfer_key:?} is owned by another tenant"
            )));
        }
        guard.insert(
            transfer_key,
            Arc::new(PeerEntry {
                owner_job,
                tenant_id,
                auth_token: Some(auth_token),
                region,
                total_len,
            }),
        );
        Ok(())
    }

    /// Verify that `transfer_key` is registered for remote streaming under `caller_tenant`
    /// with a matching constant-time `auth_token`.
    ///
    /// Returns [`PagerError::Unauthorized`] for missing keys, local-only entries, tenant
    /// mismatches, and token mismatches so callers cannot probe key existence across tenants.
    pub fn verify_remote_entry(
        &self,
        caller_tenant: ProjectId,
        transfer_key: &str,
        auth_token: &PeerTransferToken,
    ) -> Result<(), PagerError> {
        let _ = self.get_remote_entry(caller_tenant, transfer_key, auth_token)?;
        Ok(())
    }

    fn get_remote_entry(
        &self,
        caller_tenant: ProjectId,
        transfer_key: &str,
        auth_token: &PeerTransferToken,
    ) -> Result<Arc<PeerEntry>, PagerError> {
        if auth_token.is_zero() {
            return Err(PagerError::Unauthorized(
                "peer transfer authentication failed".into(),
            ));
        }
        let entry = {
            let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
            guard.get(transfer_key).cloned()
        };
        let Some(entry) = entry else {
            return Err(PagerError::Unauthorized(
                "peer transfer authentication failed".into(),
            ));
        };
        let Some(expected_token) = entry.auth_token else {
            return Err(PagerError::Unauthorized(
                "peer transfer authentication failed".into(),
            ));
        };
        if entry.tenant_id != caller_tenant || !expected_token.ct_eq(auth_token) {
            return Err(PagerError::Unauthorized(
                "peer transfer authentication failed".into(),
            ));
        }
        Ok(entry)
    }

    fn release_remote(
        &self,
        caller_tenant: ProjectId,
        transfer_key: &str,
        auth_token: &PeerTransferToken,
    ) -> Result<(), PagerError> {
        if auth_token.is_zero() {
            return Err(PagerError::Unauthorized(
                "peer transfer authentication failed".into(),
            ));
        }
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let authorized = guard.get(transfer_key).is_some_and(|entry| {
            entry.tenant_id == caller_tenant
                && entry
                    .auth_token
                    .is_some_and(|expected| expected.ct_eq(auth_token))
        });
        if !authorized {
            return Err(PagerError::Unauthorized(
                "peer transfer authentication failed".into(),
            ));
        }
        guard.remove(transfer_key);
        Ok(())
    }

    /// Pull `len` bytes from `transfer_key` at `src_offset` into `dst_fd` at `dst_offset`.
    ///
    /// Never writes bytes to disk or caches them in the blob cache.
    pub fn pull(
        &self,
        caller_tenant: ProjectId,
        transfer_key: &str,
        src_offset: u64,
        dst_fd: OwnedFd,
        dst_offset: u64,
        len: u64,
    ) -> Result<(), PagerError> {
        let entry = {
            let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
            guard.get(transfer_key).cloned().ok_or_else(|| {
                PagerError::NotFound(format!("unknown peer transfer_key {transfer_key:?}"))
            })?
        };

        if entry.tenant_id != caller_tenant {
            return Err(PagerError::Unauthorized(format!(
                "tenant {caller_tenant} is not authorized to pull peer transfer {transfer_key:?}"
            )));
        }

        let src_end = src_offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset: src_offset,
            len,
            total: entry.total_len,
        })?;
        if src_end > entry.total_len {
            return Err(PagerError::OutOfBounds {
                offset: src_offset,
                len,
                total: entry.total_len,
            });
        }

        let dst_region = MemfdRegion::from_fd(dst_fd)?;
        let dst_total = dst_region.len()? as u64;
        let dst_end = dst_offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset: dst_offset,
            len,
            total: dst_total,
        })?;
        if dst_end > dst_total {
            return Err(PagerError::OutOfBounds {
                offset: dst_offset,
                len,
                total: dst_total,
            });
        }

        if len == 0 {
            return Ok(());
        }

        let mut copied: u64 = 0;
        let chunk_cap = (len as usize).min(PEER_COPY_CHUNK);
        let mut buf = vec![0u8; chunk_cap];
        while copied < len {
            let step = ((len - copied) as usize).min(buf.len());
            let s_off =
                usize::try_from(src_offset + copied).map_err(|_| PagerError::OutOfBounds {
                    offset: src_offset,
                    len,
                    total: entry.total_len,
                })?;
            let d_off =
                usize::try_from(dst_offset + copied).map_err(|_| PagerError::OutOfBounds {
                    offset: dst_offset,
                    len,
                    total: dst_total,
                })?;
            entry.region.read_at_private_into(s_off, &mut buf[..step])?;
            dst_region.write_at(d_off, &buf[..step])?;
            copied += step as u64;
        }

        Ok(())
    }

    /// Release `transfer_key` and drop its source memfd.
    pub fn release(&self, caller_tenant: ProjectId, transfer_key: &str) -> Result<(), PagerError> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.get(transfer_key) else {
            return Err(PagerError::NotFound(format!(
                "unknown peer transfer_key {transfer_key:?}"
            )));
        };
        if existing.tenant_id != caller_tenant {
            return Err(PagerError::Unauthorized(format!(
                "tenant {caller_tenant} cannot release peer transfer {transfer_key:?}"
            )));
        }
        guard.remove(transfer_key);
        Ok(())
    }

    /// Release all active peer transfers served by `job_id`.
    pub fn release_for_job(&self, job_id: JobId) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, entry| entry.owner_job != job_id);
    }

    #[cfg(test)]
    pub(crate) fn hold_transfers(&self) -> impl Drop + '_ {
        self.entries.read().unwrap()
    }

    /// Number of currently active peer transfers.
    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns `true` if no peer transfers are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Configuration for [`PeerStreamServer`].
#[derive(Clone, Debug)]
pub struct PeerStreamConfig {
    /// Socket read/write timeout applied to each accepted peer connection.
    pub io_timeout: Duration,
    /// Maximum number of concurrent TCP peer connections handled simultaneously.
    pub max_concurrent_conns: usize,
    /// Optional TLS 1.3 mTLS configuration for accepted peer connections.
    pub tls_config: Option<Arc<ServerConfig>>,
}

impl Default for PeerStreamConfig {
    fn default() -> Self {
        Self {
            io_timeout: DEFAULT_PEER_STREAM_TIMEOUT,
            max_concurrent_conns: DEFAULT_MAX_CONCURRENT_CONNS,
            tls_config: None,
        }
    }
}

impl PeerStreamConfig {
    /// Configure optional TLS 1.3 mTLS for accepted `RVPM` peer connections.
    pub fn with_tls_config(mut self, tls_config: Arc<ServerConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }
}

/// TCP server that streams dirty memory extents directly from a [`PeerRegistry`] to remote
/// target workers over the `RVPM` protocol.
pub struct PeerStreamServer {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl PeerStreamServer {
    /// Bind a [`PeerStreamServer`] on `addr` with [`PeerStreamConfig::default`].
    pub fn bind(addr: SocketAddr, registry: Arc<PeerRegistry>) -> Result<Self, PagerError> {
        Self::bind_with_config(addr, registry, PeerStreamConfig::default())
    }

    /// Bind a [`PeerStreamServer`] on `addr` with explicit [`PeerStreamConfig`].
    pub fn bind_with_config(
        addr: SocketAddr,
        registry: Arc<PeerRegistry>,
        config: PeerStreamConfig,
    ) -> Result<Self, PagerError> {
        if config.io_timeout.is_zero() {
            return Err(PagerError::InvalidRequest(
                "io_timeout must be non-zero".into(),
            ));
        }
        if config.max_concurrent_conns == 0 {
            return Err(PagerError::InvalidConfig(
                "max_concurrent_conns must be greater than zero".into(),
            ));
        }

        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let shutdown_bg = Arc::clone(&shutdown);
        let handles_bg = Arc::clone(&conn_handles);
        let accept_thread = thread::Builder::new()
            .name("rvisor-peer-stream-accept".into())
            .spawn(move || {
                accept_loop(
                    listener,
                    registry,
                    config,
                    shutdown_bg,
                    active_conns,
                    handles_bg,
                );
            })?;

        Ok(Self {
            local_addr,
            shutdown,
            accept_thread: Some(accept_thread),
            conn_handles,
        })
    }

    /// Return the bound local socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for PeerStreamServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let wake_addr = wake_connect_addr(self.local_addr);
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(200));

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

/// TCP client for streaming dirty memory extents from a remote [`PeerStreamServer`] into a
/// local destination [`MemfdRegion`].
#[derive(Clone, Debug)]
pub struct PeerStreamClient {
    addr: SocketAddr,
    timeout: Duration,
    tls: Option<(ServerName<'static>, Arc<ClientConfig>)>,
}

impl PeerStreamClient {
    /// Construct a client targeting `addr` with [`DEFAULT_PEER_STREAM_TIMEOUT`].
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            timeout: DEFAULT_PEER_STREAM_TIMEOUT,
            tls: None,
        }
    }

    /// Override the connect, read, and write timeout for requests made by this client.
    ///
    /// A zero duration is rejected with [`PagerError::InvalidRequest`] when connecting so
    /// timeouts are never silently disabled.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Configure optional TLS 1.3 mTLS for outgoing `RVPM` connections.
    pub fn with_tls_config(
        mut self,
        server_name: ServerName<'static>,
        tls_config: Arc<ClientConfig>,
    ) -> Self {
        self.tls = Some((server_name, tls_config));
        self
    }

    /// Target server address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stream `ranges` from the remote `transfer_key` directly into `dst`, verifying the
    /// per-range CRC-32 checksum on every extent.
    ///
    /// Never writes bytes to disk or caches them in the blob cache.
    ///
    /// # Streaming write-before-CRC-32 semantics
    ///
    /// To keep client RAM bounded at 256 KiB regardless of extent size, each chunk is streamed
    /// directly into `dst` as it arrives from the socket, before the range's trailing CRC-32
    /// checksum is verified. If this call returns [`PagerError::VerificationFailed`] (or any
    /// mid-stream I/O error), `dst` may already contain partially written or corrupted bytes;
    /// the caller must discard `dst` (or overwrite the failed extents) and must not resume a
    /// sandbox from it.
    pub fn pull_ranges_into_memfd(
        &self,
        tenant_id: ProjectId,
        transfer_key: &str,
        auth_token: &PeerTransferToken,
        ranges: &[DirtyExtentRange],
        dst: &MemfdRegion,
    ) -> Result<PeerTransferStats, PagerError> {
        let started = Instant::now();
        validate_transfer_key(transfer_key)?;
        if ranges.len() > MAX_RANGES_PER_PULL {
            return Err(PagerError::InvalidRequest(format!(
                "requested {} ranges exceeds maximum {MAX_RANGES_PER_PULL}",
                ranges.len()
            )));
        }

        let dst_total = dst.len()? as u64;
        let mut total_bytes: u64 = 0;
        let mut max_range_len: u64 = 0;
        for r in ranges {
            let dst_end = r
                .dst_offset
                .checked_add(r.len)
                .ok_or(PagerError::OutOfBounds {
                    offset: r.dst_offset,
                    len: r.len,
                    total: dst_total,
                })?;
            if dst_end > dst_total {
                return Err(PagerError::OutOfBounds {
                    offset: r.dst_offset,
                    len: r.len,
                    total: dst_total,
                });
            }
            total_bytes = total_bytes.checked_add(r.len).ok_or_else(|| {
                PagerError::InvalidRequest("total peer pull byte length overflow".into())
            })?;
            if total_bytes > MAX_BYTES_PER_PULL {
                return Err(PagerError::InvalidRequest(format!(
                    "total peer pull size {total_bytes} exceeds maximum {MAX_BYTES_PER_PULL}"
                )));
            }
            if r.len > max_range_len {
                max_range_len = r.len;
            }
        }

        let mut stream = self.connect()?;

        // Encode the entire request into one contiguous buffer so it transmits in a single write.
        let key_bytes = transfer_key.as_bytes();
        let req_len = 10 + 8 + 32 + 2 + key_bytes.len() + 4 + ranges.len() * 16;
        let mut req = Vec::with_capacity(req_len);
        req.extend_from_slice(&PEER_STREAM_MAGIC);
        req.extend_from_slice(&PEER_STREAM_VERSION.to_le_bytes());
        req.extend_from_slice(&OP_PULL_RANGES.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes()); // flags
        req.extend_from_slice(&tenant_id.to_le_bytes());
        req.extend_from_slice(auth_token.as_bytes());
        req.extend_from_slice(&(key_bytes.len() as u16).to_le_bytes());
        req.extend_from_slice(key_bytes);
        req.extend_from_slice(&(ranges.len() as u32).to_le_bytes());
        for r in ranges {
            req.extend_from_slice(&r.src_offset.to_le_bytes());
            req.extend_from_slice(&r.len.to_le_bytes());
        }
        stream.write_all(&req)?;
        stream.flush()?;

        let mut reader = BufReader::with_capacity(64 * 1024, &mut stream);
        read_response_status(&mut reader)?;

        let buf_cap = (max_range_len.min(PEER_COPY_CHUNK as u64)) as usize;
        let mut buf = vec![0u8; buf_cap];

        for (idx, r) in ranges.iter().enumerate() {
            let wire_len = read_u64_le(&mut reader)?;
            if wire_len != r.len {
                return Err(PagerError::Protocol(format!(
                    "peer range {idx} length mismatch: expected {}, got {wire_len}",
                    r.len
                )));
            }

            let mut crc = Crc32::new();
            let mut copied: u64 = 0;
            while copied < wire_len {
                let step = ((wire_len - copied) as usize).min(buf.len());
                reader.read_exact(&mut buf[..step])?;
                crc.update(&buf[..step]);
                let d_off = usize::try_from(r.dst_offset + copied).map_err(|_| {
                    PagerError::OutOfBounds {
                        offset: r.dst_offset,
                        len: r.len,
                        total: dst_total,
                    }
                })?;
                dst.write_at(d_off, &buf[..step])?;
                copied += step as u64;
            }

            let expected_crc = read_u32_le(&mut reader)?;
            let actual_crc = crc.finalize();
            if actual_crc != expected_crc {
                return Err(PagerError::VerificationFailed(format!(
                    "peer stream checksum mismatch on range {idx} (dst_offset={}, len={}): expected {expected_crc:#010x}, got {actual_crc:#010x}",
                    r.dst_offset, r.len
                )));
            }
        }

        Ok(PeerTransferStats {
            ranges_transferred: ranges.len(),
            bytes_transferred: total_bytes,
            elapsed: started.elapsed(),
        })
    }

    /// Release `transfer_key` on the remote [`PeerStreamServer`] once migration finishes.
    pub fn release(
        &self,
        tenant_id: ProjectId,
        transfer_key: &str,
        auth_token: &PeerTransferToken,
    ) -> Result<(), PagerError> {
        validate_transfer_key(transfer_key)?;

        let mut stream = self.connect()?;
        let key_bytes = transfer_key.as_bytes();
        let mut req = Vec::with_capacity(10 + 8 + 32 + 2 + key_bytes.len());
        req.extend_from_slice(&PEER_STREAM_MAGIC);
        req.extend_from_slice(&PEER_STREAM_VERSION.to_le_bytes());
        req.extend_from_slice(&OP_RELEASE.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes()); // flags
        req.extend_from_slice(&tenant_id.to_le_bytes());
        req.extend_from_slice(auth_token.as_bytes());
        req.extend_from_slice(&(key_bytes.len() as u16).to_le_bytes());
        req.extend_from_slice(key_bytes);
        stream.write_all(&req)?;
        stream.flush()?;

        let mut reader = BufReader::with_capacity(4 * 1024, &mut stream);
        read_response_status(&mut reader)
    }

    fn connect(&self) -> Result<PeerClientStream, PagerError> {
        if self.timeout.is_zero() {
            return Err(PagerError::InvalidRequest(
                "peer stream client timeout must be non-zero".into(),
            ));
        }
        let deadline = Instant::now() + self.timeout;
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_nodelay(true)?;
        match &self.tls {
            Some((server_name, tls_config)) => {
                let mut conn = ClientConnection::new(Arc::clone(tls_config), server_name.clone())
                    .map_err(|e| PagerError::Io(io::Error::other(e)))?;
                complete_client_handshake(&mut conn, &mut stream, deadline)?;
                stream.set_read_timeout(Some(self.timeout))?;
                stream.set_write_timeout(Some(self.timeout))?;
                Ok(PeerClientStream::Tls(Box::new(StreamOwned::new(
                    conn, stream,
                ))))
            }
            None => {
                stream.set_read_timeout(Some(self.timeout))?;
                stream.set_write_timeout(Some(self.timeout))?;
                Ok(PeerClientStream::Plain(stream))
            }
        }
    }
}

enum PeerClientStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for PeerClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for PeerClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn complete_client_handshake(
    conn: &mut ClientConnection,
    stream: &mut TcpStream,
    deadline: Instant,
) -> io::Result<()> {
    while conn.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "peer stream client TLS handshake timed out",
            ));
        }
        stream.set_read_timeout(Some(rem))?;
        stream.set_write_timeout(Some(rem))?;
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during peer stream client TLS handshake",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("peer stream client TLS handshake timed out: {e}"),
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn complete_server_handshake(
    conn: &mut ServerConnection,
    stream: &mut TcpStream,
    deadline: Instant,
) -> io::Result<()> {
    while conn.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "peer stream server TLS handshake timed out",
            ));
        }
        stream.set_read_timeout(Some(rem))?;
        stream.set_write_timeout(Some(rem))?;
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during peer stream server TLS handshake",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("peer stream server TLS handshake timed out: {e}"),
                ));
            }
            Err(e) => {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(1).min(rem)));
                while conn.wants_write() {
                    match conn.write_tls(stream) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(we) if we.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = stream.flush();
                return Err(e);
            }
        }
    }
    Ok(())
}

struct ConnPermit {
    active: Arc<AtomicUsize>,
}

impl ConnPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = active.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Release);
    }
}

fn wake_connect_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

fn accept_loop(
    listener: TcpListener,
    registry: Arc<PeerRegistry>,
    config: PeerStreamConfig,
    shutdown: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    loop {
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                match err.kind() {
                    io::ErrorKind::Interrupted
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut => continue,
                    _ => {
                        // Back off briefly on resource-exhaustion / transient OS errors
                        // (e.g. EMFILE/ENFILE) instead of permanently killing the accept thread.
                        thread::sleep(Duration::from_millis(10));
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                }
            }
        };

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        reap_finished_handles(&conn_handles);

        let Some(permit) = ConnPermit::try_acquire(&active_conns, config.max_concurrent_conns)
        else {
            if config.tls_config.is_none()
                && stream
                    .set_write_timeout(Some(Duration::from_millis(500)))
                    .is_ok()
            {
                let err = PagerError::QuotaExceeded(format!(
                    "peer stream server reached max_concurrent_conns ({})",
                    config.max_concurrent_conns
                ));
                let _ = write_error_response(&mut stream, &err);
            }
            continue;
        };

        let reg = Arc::clone(&registry);
        let timeout = config.io_timeout;
        let tls_config = config.tls_config.clone();
        match thread::Builder::new()
            .name("rvisor-peer-stream-conn".into())
            .spawn(move || {
                let _permit = permit;
                handle_connection(stream, &reg, timeout, tls_config);
            }) {
            Ok(handle) => {
                conn_handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(handle);
            }
            Err(_) => {
                // Permit drops automatically on spawn failure.
            }
        }
    }
}

fn reap_finished_handles(conn_handles: &Mutex<Vec<JoinHandle<()>>>) {
    let mut finished = Vec::new();
    {
        let mut guard = conn_handles.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                finished.push(guard.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for handle in finished {
        let _ = handle.join();
    }
}

fn handle_connection(
    mut stream: TcpStream,
    registry: &PeerRegistry,
    timeout: Duration,
    tls_config: Option<Arc<ServerConfig>>,
) {
    let _ = stream.set_nodelay(true);
    if stream.set_read_timeout(Some(timeout)).is_err()
        || stream.set_write_timeout(Some(timeout)).is_err()
    {
        return;
    }

    match tls_config {
        Some(cfg) => {
            let Ok(mut conn) = ServerConnection::new(cfg) else {
                return;
            };
            let deadline = Instant::now() + timeout;
            if complete_server_handshake(&mut conn, &mut stream, deadline).is_err() {
                return;
            }
            if stream.set_read_timeout(Some(timeout)).is_err()
                || stream.set_write_timeout(Some(timeout)).is_err()
            {
                return;
            }
            let mut tls_stream = StreamOwned::new(conn, stream);
            let _ = handle_connection_stream(&mut tls_stream, registry);
        }
        None => {
            let _ = handle_connection_stream(&mut stream, registry);
        }
    }
}

fn handle_connection_stream<S: Read + Write>(
    stream: &mut S,
    registry: &PeerRegistry,
) -> io::Result<()> {
    let result = {
        let mut reader = BufReader::with_capacity(64 * 1024, &mut *stream);
        read_and_validate_request(&mut reader, registry)
    };

    match result {
        Ok(PeerServerAction::PullRanges {
            entry,
            ranges,
            max_range_len,
        }) => {
            let mut writer = BufWriter::with_capacity(64 * 1024, &mut *stream);
            if stream_ranges_response(&mut writer, &entry, &ranges, max_range_len).is_ok() {
                let _ = writer.flush();
            }
        }
        Ok(PeerServerAction::Release) => {
            let mut writer = BufWriter::with_capacity(128, &mut *stream);
            if write_ok_header(&mut writer).is_ok() {
                let _ = writer.flush();
            }
        }
        Err(PeerRequestReadError::CleanEof) => {}
        Err(PeerRequestReadError::Pager(err)) => {
            let _ = write_error_response(stream, &err);
        }
    }
    Ok(())
}

enum PeerServerAction {
    PullRanges {
        entry: Arc<PeerEntry>,
        ranges: Vec<(u64, u64)>,
        max_range_len: u64,
    },
    Release,
}

enum PeerRequestReadError {
    CleanEof,
    Pager(PagerError),
}

impl From<PagerError> for PeerRequestReadError {
    fn from(err: PagerError) -> Self {
        Self::Pager(err)
    }
}

impl From<io::Error> for PeerRequestReadError {
    fn from(err: io::Error) -> Self {
        Self::Pager(PagerError::Io(err))
    }
}

fn read_and_validate_request<R: Read>(
    reader: &mut R,
    registry: &PeerRegistry,
) -> Result<PeerServerAction, PeerRequestReadError> {
    let mut header = [0u8; 10];
    match read_exact_or_clean_eof(reader, &mut header)? {
        true => {}
        false => return Err(PeerRequestReadError::CleanEof),
    }

    if header[0..4] != PEER_STREAM_MAGIC {
        return Err(PagerError::Protocol("invalid RVPM magic".into()).into());
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != PEER_STREAM_VERSION {
        return Err(PagerError::UnsupportedVersion {
            found: version,
            min: PEER_STREAM_VERSION,
            max: PEER_STREAM_VERSION,
        }
        .into());
    }
    let op = u16::from_le_bytes([header[6], header[7]]);
    let flags = u16::from_le_bytes([header[8], header[9]]);
    if flags != 0 {
        return Err(PagerError::InvalidRequest(format!(
            "unsupported RVPM request flags {flags:#x}"
        ))
        .into());
    }

    let tenant_id = read_u64_le(reader)?;
    let mut token_bytes = [0u8; 32];
    reader.read_exact(&mut token_bytes)?;
    let auth_token = PeerTransferToken(token_bytes);

    let key_len = usize::from(read_u16_le(reader)?);
    if key_len == 0 || key_len > MAX_TRANSFER_KEY_LEN {
        return Err(PagerError::InvalidRequest(format!(
            "invalid peer transfer_key length {key_len} (must be 1..={MAX_TRANSFER_KEY_LEN})"
        ))
        .into());
    }
    let mut key_buf = vec![0u8; key_len];
    reader.read_exact(&mut key_buf)?;
    let transfer_key = String::from_utf8(key_buf)
        .map_err(|_| PagerError::InvalidRequest("peer transfer_key is not valid UTF-8".into()))?;

    match op {
        OP_PULL_RANGES => {
            // Authenticate before reading/allocating the caller-supplied range list so
            // unauthenticated peers cannot trigger range vector allocations.
            let entry = registry.get_remote_entry(tenant_id, &transfer_key, &auth_token)?;

            let range_count = read_u32_le(reader)? as usize;
            if range_count > MAX_RANGES_PER_PULL {
                return Err(PagerError::InvalidRequest(format!(
                    "range_count {range_count} exceeds maximum {MAX_RANGES_PER_PULL}"
                ))
                .into());
            }

            let mut ranges = Vec::with_capacity(range_count);
            for _ in 0..range_count {
                let src_offset = read_u64_le(reader)?;
                let len = read_u64_le(reader)?;
                ranges.push((src_offset, len));
            }

            let mut total_bytes: u64 = 0;
            let mut max_range_len: u64 = 0;
            for &(src_offset, len) in &ranges {
                let src_end = src_offset.checked_add(len).ok_or(PagerError::OutOfBounds {
                    offset: src_offset,
                    len,
                    total: entry.total_len,
                })?;
                if src_end > entry.total_len {
                    return Err(PagerError::OutOfBounds {
                        offset: src_offset,
                        len,
                        total: entry.total_len,
                    }
                    .into());
                }
                total_bytes = total_bytes.checked_add(len).ok_or_else(|| {
                    PagerError::InvalidRequest("total peer pull byte length overflow".into())
                })?;
                if total_bytes > MAX_BYTES_PER_PULL {
                    return Err(PagerError::InvalidRequest(format!(
                        "total peer pull size {total_bytes} exceeds maximum {MAX_BYTES_PER_PULL}"
                    ))
                    .into());
                }
                if len > max_range_len {
                    max_range_len = len;
                }
            }

            Ok(PeerServerAction::PullRanges {
                entry,
                ranges,
                max_range_len,
            })
        }
        OP_RELEASE => {
            registry.release_remote(tenant_id, &transfer_key, &auth_token)?;
            Ok(PeerServerAction::Release)
        }
        other => Err(PagerError::InvalidRequest(format!("unknown RVPM op {other}")).into()),
    }
}

fn stream_ranges_response<W: Write>(
    writer: &mut W,
    entry: &PeerEntry,
    ranges: &[(u64, u64)],
    max_range_len: u64,
) -> Result<(), PagerError> {
    write_ok_header(writer)?;

    let buf_cap = (max_range_len.min(PEER_COPY_CHUNK as u64)) as usize;
    let mut buf = vec![0u8; buf_cap];

    for &(src_offset, len) in ranges {
        writer.write_all(&len.to_le_bytes())?;
        let mut crc = Crc32::new();
        let mut copied: u64 = 0;
        while copied < len {
            let step = ((len - copied) as usize).min(buf.len());
            let s_off =
                usize::try_from(src_offset + copied).map_err(|_| PagerError::OutOfBounds {
                    offset: src_offset,
                    len,
                    total: entry.total_len,
                })?;
            entry.region.read_at_private_into(s_off, &mut buf[..step])?;
            crc.update(&buf[..step]);
            writer.write_all(&buf[..step])?;
            copied += step as u64;
        }
        writer.write_all(&crc.finalize().to_le_bytes())?;
    }

    Ok(())
}

fn write_ok_header<W: Write>(writer: &mut W) -> io::Result<()> {
    let mut header = [0u8; 8];
    header[0..4].copy_from_slice(&PEER_STREAM_MAGIC);
    header[4..6].copy_from_slice(&PEER_STREAM_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&STATUS_OK.to_le_bytes());
    writer.write_all(&header)
}

fn write_error_response<W: Write>(writer: &mut W, err: &PagerError) -> io::Result<()> {
    let (code, msg) = err.to_wire();
    let msg_bytes = truncate_utf8_bytes(&msg, MAX_ERROR_MSG_LEN);
    let mut out = Vec::with_capacity(8 + 2 + msg_bytes.len());
    out.extend_from_slice(&PEER_STREAM_MAGIC);
    out.extend_from_slice(&PEER_STREAM_VERSION.to_le_bytes());
    out.extend_from_slice(&(code as u16).to_le_bytes());
    out.extend_from_slice(&(msg_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(msg_bytes);
    writer.write_all(&out)?;
    writer.flush()
}

fn read_response_status<R: Read>(reader: &mut R) -> Result<(), PagerError> {
    let mut header = [0u8; 8];
    reader.read_exact(&mut header)?;
    if header[0..4] != PEER_STREAM_MAGIC {
        return Err(PagerError::Protocol("invalid RVPM response magic".into()));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != PEER_STREAM_VERSION {
        return Err(PagerError::UnsupportedVersion {
            found: version,
            min: PEER_STREAM_VERSION,
            max: PEER_STREAM_VERSION,
        });
    }
    let status = u16::from_le_bytes([header[6], header[7]]);
    if status == STATUS_OK {
        return Ok(());
    }

    let msg_len = usize::from(read_u16_le(reader)?);
    if msg_len > MAX_ERROR_MSG_LEN {
        return Err(PagerError::Protocol(format!(
            "RVPM error message length {msg_len} exceeds cap {MAX_ERROR_MSG_LEN}"
        )));
    }
    let mut msg_buf = vec![0u8; msg_len];
    reader.read_exact(&mut msg_buf)?;
    let msg = String::from_utf8_lossy(&msg_buf).into_owned();
    let code = ErrorCode::from_u16(status).unwrap_or(ErrorCode::Internal);
    Err(PagerError::from_wire(code, msg))
}

fn validate_transfer_key(transfer_key: &str) -> Result<(), PagerError> {
    if transfer_key.is_empty() {
        return Err(PagerError::InvalidRequest(
            "peer transfer_key must not be empty".into(),
        ));
    }
    if transfer_key.len() > MAX_TRANSFER_KEY_LEN {
        return Err(PagerError::InvalidRequest(format!(
            "peer transfer_key length {} exceeds maximum {MAX_TRANSFER_KEY_LEN}",
            transfer_key.len()
        )));
    }
    Ok(())
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

/// Reads `buf.len()` bytes; returns `Ok(false)` if the peer closed cleanly before sending any byte.
fn read_exact_or_clean_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut read_total = 0;
    while read_total < buf.len() {
        match reader.read(&mut buf[read_total..]) {
            Ok(0) if read_total == 0 => return Ok(false),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated RVPM header",
                ));
            }
            Ok(n) => read_total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

fn read_u16_le<R: Read>(reader: &mut R) -> io::Result<u16> {
    let mut b = [0u8; 2];
    reader.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32_le<R: Read>(reader: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    reader.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64_le<R: Read>(reader: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    reader.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

/// Precomputed IEEE 802.3 CRC-32 lookup table (pure Rust, zero external dependencies).
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Streaming IEEE 802.3 CRC-32 hasher.
pub(crate) struct Crc32 {
    state: u32,
}

impl Crc32 {
    #[inline]
    pub(crate) fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    #[inline]
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        let mut crc = self.state;
        for &b in bytes {
            let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
            crc = (crc >> 8) ^ CRC32_TABLE[idx];
        }
        self.state = crc;
    }

    #[inline]
    pub(crate) fn finalize(self) -> u32 {
        !self.state
    }
}

/// Compute an IEEE 802.3 CRC-32 checksum over a single byte slice using [`Crc32`].
#[inline]
pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32::new();
    hasher.update(bytes);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_ct_eq_and_redacted_debug() {
        let a = PeerTransferToken::new([0xAB; 32]);
        let b = PeerTransferToken::new([0xAB; 32]);
        let mut c_bytes = [0xAB; 32];
        c_bytes[31] = 0xAC;
        let c = PeerTransferToken::new(c_bytes);
        let z = PeerTransferToken::new([0u8; 32]);

        assert!(a.ct_eq(&b));
        assert_eq!(a, b);
        assert!(!a.ct_eq(&c));
        assert_ne!(a, c);
        assert!(z.is_zero());
        assert!(!a.is_zero());
        assert_eq!(format!("{a:?}"), "PeerTransferToken(<redacted>)");
    }

    #[test]
    fn crc32_matches_standard_vector() {
        let mut crc = Crc32::new();
        crc.update(b"1234");
        crc.update(b"56789");
        assert_eq!(crc.finalize(), 0xCBF4_3926);
    }
}
