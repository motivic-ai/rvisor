//! Cross-region client pool (`SyncDictDelta`, `SyncCounterDelta`, and `Global` home-region
//! forwarding). Replication within a region is Raft (`crate::raft_log`).

use std::collections::HashMap;
use std::io::Write;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_protocol::JobId;

use crate::auth::ForwardedGrant;
use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinReader, BinWriter, CounterDeltaSlot, DictDeltaEntry, FLAG_GRANT, FrameHeader,
    GRANT_HANDLE_LEN, MAX_DATA_FRAME_LEN, Opcode, decode_error_payload, read_raw_frame,
    write_frame,
};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::server::MAX_GRANTS_PER_CONNECTION;
use crate::tls::{
    BufferedConn, complete_client_handshake, default_tls_server_name, shutdown_client_tls,
};

const PEER_IO_TIMEOUT: Duration = Duration::from_secs(5);
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_POOLED_CONNS_PER_REGION: usize = 16;

/// Default number of consecutive cross-region transport failures before a peer region transitions
/// from [`RegionHealth::Degraded`] to [`RegionHealth::Blackout`].
pub const DEFAULT_BLACKOUT_FAILURE_THRESHOLD: u32 = 3;

/// Explicit peer region health state tracked per configured remote region.
///
/// Lifecycle: `Healthy -> Degraded -> Blackout -> Recovering -> Healthy`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum RegionHealth {
    /// Peer region is reachable and synchronized.
    #[default]
    Healthy,
    /// Peer region experienced one or more consecutive transport failures below the blackout
    /// threshold.
    Degraded,
    /// Peer region is in confirmed blackout; global-object forwarding fails fast while periodic
    /// health probes detect recovery.
    Blackout,
    /// Peer region became reachable again after `Degraded`/`Blackout` and is completing full CRDT
    /// anti-entropy convergence before returning to `Healthy`.
    Recovering,
}

#[inline]
pub(crate) fn is_connectivity_error(err: &DataError) -> bool {
    matches!(
        err,
        DataError::Io(_) | DataError::Timeout(_) | DataError::Draining(_)
    )
}

/// Returns `true` ONLY for strictly idempotent opcodes that are safe to retry after request bytes
/// have been written to a socket. Mutating or cursor-advancing opcodes MUST NEVER be retried
/// after writing!
pub const fn is_retryable_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::Hello
            | Opcode::Ping
            | Opcode::ListObjects
            | Opcode::OpenObject
            | Opcode::ObjectScan
            | Opcode::RingStats
            | Opcode::QueueStats
            | Opcode::QueuePeek
            | Opcode::DictGet
            | Opcode::DictKeys
            | Opcode::DictScan
            | Opcode::DictChanges
            | Opcode::DictLen
            | Opcode::CounterGet
            | Opcode::LockCheck
            | Opcode::FutureAwait
            | Opcode::SyncDictDelta
            | Opcode::SyncCounterDelta
    )
}

/// Extract `wait_ms` from long-poll request payloads so forwarded RPCs never prematurely time out.
pub fn extract_wait_ms(opcode: Opcode, payload: &[u8]) -> u32 {
    let mut r = BinReader::new(payload);
    let parsed: Result<u32, DataError> = match opcode {
        Opcode::RingFetch => (|| {
            let _object_id = r.read_u64()?;
            let _reader_id = r.read_str_slice()?;
            let _from_seq = r.read_u64()?;
            let _max_items = r.read_u32()?;
            let _max_bytes = r.read_u32()?;
            r.read_u32()
        })(),
        Opcode::QueueGet => (|| {
            let _object_id = r.read_u64()?;
            let _consumer_id = r.read_str_slice()?;
            let _max_items = r.read_u32()?;
            r.read_u32()
        })(),
        Opcode::LockAcquire => (|| {
            let _object_id = r.read_u64()?;
            let _holder_id = r.read_str_slice()?;
            let _mode = r.read_u8()?;
            let _ttl_ms = r.read_u64()?;
            r.read_u32()
        })(),
        Opcode::FutureAwait => (|| {
            let _object_id = r.read_u64()?;
            let _read_token = r.read_u128()?;
            r.read_u32()
        })(),
        Opcode::FutureSubscribe => (|| {
            let _object_id = r.read_u64()?;
            let _read_token = r.read_u128()?;
            let _subscriber_id = r.read_str_slice()?;
            r.read_u32()
        })(),
        Opcode::DictChanges => (|| {
            let _object_id = r.read_u64()?;
            let _after_version = r.read_u64()?;
            let _after_key = r.read_bytes_slice()?;
            let _limit = r.read_u32()?;
            r.read_u32()
        })(),
        _ => Ok(0),
    };
    parsed.unwrap_or(0)
}

/// Compute per-call socket read timeout (`max(5s, clamped_wait_ms + 5s)`).
pub fn read_timeout_for_request(opcode: Opcode, payload: &[u8]) -> Duration {
    let wait_ms = extract_wait_ms(opcode, payload).min(MAX_LONG_POLL_WAIT_MS);
    PEER_IO_TIMEOUT.max(Duration::from_millis(u64::from(wait_ms)) + PEER_IO_TIMEOUT)
}

/// Bidirectional stream transport used by replication & cross-region clients.
enum PeerTransport {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl PeerTransport {
    fn connect(
        addr: &str,
        tls_config: Option<&Arc<ClientConfig>>,
        server_name: &ServerName<'static>,
    ) -> Result<Self, DataError> {
        #[cfg(unix)]
        if let Some(path) = addr
            .strip_prefix("unix://")
            .or_else(|| addr.strip_prefix("unix:"))
        {
            if tls_config.is_some() {
                return Err(DataError::InvalidArgument(
                    "TLS is only supported for TCP peer addresses".into(),
                ));
            }
            let stream = UnixStream::connect(path)?;
            let _ = stream.set_read_timeout(Some(PEER_IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(PEER_IO_TIMEOUT));
            return Ok(Self::Unix(stream));
        }
        use std::net::ToSocketAddrs;
        let sock_addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| DataError::InvalidArgument(format!("cannot resolve peer '{addr}'")))?;
        let stream = TcpStream::connect_timeout(&sock_addr, PEER_CONNECT_TIMEOUT)?;
        let _ = stream.set_nodelay(true);
        if let Some(cfg) = tls_config {
            let tls_stream = complete_client_handshake(
                Arc::clone(cfg),
                server_name.clone(),
                stream,
                PEER_IO_TIMEOUT,
            )?;
            let _ = tls_stream.sock.set_read_timeout(Some(PEER_IO_TIMEOUT));
            let _ = tls_stream.sock.set_write_timeout(Some(PEER_IO_TIMEOUT));
            return Ok(Self::Tls(Box::new(tls_stream)));
        }
        let _ = stream.set_read_timeout(Some(PEER_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(PEER_IO_TIMEOUT));
        Ok(Self::Tcp(stream))
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Tls(s) => s.sock.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn shutdown_tls(&mut self) {
        if let Self::Tls(s) = self {
            shutdown_client_tls(s);
        }
    }
}

impl std::io::Read for PeerTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for PeerTransport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Tls(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Persistent `RVDT` connection with auto-reconnect for peer replication or cross-region RPCs.
struct PersistentRpcConn {
    addr: String,
    tls_config: Option<Arc<ClientConfig>>,
    server_name: ServerName<'static>,
    io: Option<BufferedConn<PeerTransport>>,
    next_stream_id: u64,
    read_buf: Vec<u8>,
    /// Connection-local grant handles established via `Opcode::GrantPresentForwarded`, keyed by
    /// `JobId`. Cleared unconditionally on disconnect so stale handles are never sent on a new
    /// connection.
    forwarded_grants: HashMap<JobId, (Arc<ForwardedGrant>, u32)>,
    /// Whether the last call ended in a complete frame from the peer.
    answered: bool,
}

impl PersistentRpcConn {
    fn new(
        addr: String,
        tls_config: Option<Arc<ClientConfig>>,
        server_name: ServerName<'static>,
    ) -> Self {
        Self {
            addr,
            tls_config,
            server_name,
            io: None,
            next_stream_id: 1,
            read_buf: Vec::with_capacity(64 * 1024),
            forwarded_grants: HashMap::new(),
            answered: false,
        }
    }

    fn is_connected(&self) -> bool {
        self.io.is_some()
    }

    fn disconnect(&mut self) {
        self.forwarded_grants.clear();
        if let Some(mut io) = self.io.take() {
            io.get_mut().shutdown_tls();
        }
    }
}

impl Drop for PersistentRpcConn {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl PersistentRpcConn {
    fn ensure_connected(&mut self) -> Result<(), DataError> {
        if self.io.is_none() {
            let t =
                PeerTransport::connect(&self.addr, self.tls_config.as_ref(), &self.server_name)?;
            self.io = Some(BufferedConn::new(t, 64 * 1024, 64 * 1024));
        }
        Ok(())
    }

    fn set_read_timeout(&mut self, timeout: Duration) {
        if let Some(ref io) = self.io {
            let _ = io.get_ref().set_read_timeout(Some(timeout));
        }
    }

    /// A request that is not retried ([`is_retryable_opcode`]) and fails after it was written
    /// answers `Timeout`: the peer may have applied it. A failure before that, and an error
    /// status the peer itself sent, are returned as they are.
    fn call_raw_with_timeout(
        &mut self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
        read_timeout: Duration,
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        self.answered = false;
        if payload.len() > MAX_DATA_FRAME_LEN as usize {
            return Err(DataError::InvalidFrame(format!(
                "outgoing payload {} exceeds max {MAX_DATA_FRAME_LEN}",
                payload.len()
            )));
        }
        let retryable = is_retryable_opcode(opcode);
        let mut last_err = None;
        for attempt in 0..2 {
            if let Err(e) = self.ensure_connected() {
                // Nothing was sent, whatever the reason: a handshake that timed out included.
                last_err = Some(match e {
                    DataError::Timeout(msg) => DataError::Io(msg),
                    e => e,
                });
                self.disconnect();
                if attempt == 0 {
                    continue;
                }
                break;
            }
            self.set_read_timeout(read_timeout);
            let sid = self.next_stream_id;
            self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
            let req_hdr =
                FrameHeader::request(opcode, flags & !FLAG_GRANT, sid, payload.len() as u32);

            let io = self.io.as_mut().unwrap();
            // Outer error: the exchange failed. Inner error: the peer's own answer.
            let exchange = (|| -> Result<Result<(FrameHeader, Vec<u8>), DataError>, DataError> {
                write_frame(io, &req_hdr, payload)?;
                io.flush()?;
                let Some(raw) = read_raw_frame(io, &mut self.read_buf)? else {
                    return Err(DataError::Io("peer closed connection".into()));
                };
                let hdr = raw.validate(true)?;
                Ok(match hdr.status {
                    StatusCode::Ok => Ok((hdr, self.read_buf.clone())),
                    StatusCode::Timeout => Err(DataError::Timeout(
                        match decode_error_payload(hdr.status, &self.read_buf) {
                            DataError::Timeout(msg) => msg,
                            undecodable => undecodable.to_string(),
                        },
                    )),
                    status => Err(decode_error_payload(status, &self.read_buf)),
                })
            })();

            self.answered = exchange.is_ok();
            match exchange {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(peer_err)) => {
                    if matches!(
                        peer_err,
                        DataError::InvalidFrame(_) | DataError::Draining(_)
                    ) {
                        self.disconnect();
                    }
                    return Err(peer_err);
                }
                Err(err) => {
                    self.disconnect();
                    if !retryable {
                        return Err(DataError::Timeout(format!(
                            "peer {} failed after the request was sent: {err}",
                            self.addr
                        )));
                    }
                    let err = match err {
                        DataError::Io(_) => err,
                        other => DataError::Io(other.to_string()),
                    };
                    if attempt == 1 {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| DataError::Io("peer RPC failed".into())))
    }

    /// Present `grant` to the peer via `Opcode::GrantPresentForwarded` on this connection.
    ///
    /// Idempotent: if a pooled idle connection had closed before receiving a reply, reconnects
    /// once and retries `GrantPresentForwarded`. Peer errors (`Unauthorized`, `FencingTokenStale`,
    /// `NotLeader`, etc.) propagate immediately without caching.
    fn present_forwarded_grant(&mut self, grant: &Arc<ForwardedGrant>) -> Result<u32, DataError> {
        let mut w = BinWriter::with_capacity(8 + grant.holder.len() + grant.raw_bytes.len());
        w.write_str(&grant.holder);
        w.write_bytes(&grant.raw_bytes);
        let payload = w.as_slice();
        if payload.len() > MAX_DATA_FRAME_LEN as usize {
            return Err(DataError::InvalidFrame(format!(
                "outgoing GrantPresentForwarded payload {} exceeds max {MAX_DATA_FRAME_LEN}",
                payload.len()
            )));
        }

        let mut last_err = None;
        for attempt in 0..2 {
            if let Err(e) = self.ensure_connected() {
                last_err = Some(match e {
                    DataError::Timeout(msg) => DataError::Io(msg),
                    e => e,
                });
                self.disconnect();
                if attempt == 0 {
                    continue;
                }
                break;
            }
            self.set_read_timeout(PEER_IO_TIMEOUT);
            let sid = self.next_stream_id;
            self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
            let req_hdr =
                FrameHeader::request(Opcode::GrantPresentForwarded, 0, sid, payload.len() as u32);

            let io = self.io.as_mut().unwrap();
            let exchange = (|| -> Result<Result<u32, DataError>, DataError> {
                write_frame(io, &req_hdr, payload)?;
                io.flush()?;
                let Some(raw) = read_raw_frame(io, &mut self.read_buf)? else {
                    return Err(DataError::Io("peer closed connection".into()));
                };
                let hdr = raw.validate(true)?;
                Ok(match hdr.status {
                    StatusCode::Ok => {
                        let mut r = BinReader::new(&self.read_buf);
                        let handle = r.read_u32()?;
                        r.finish()?;
                        Ok(handle)
                    }
                    StatusCode::Timeout => Err(DataError::Timeout(
                        match decode_error_payload(hdr.status, &self.read_buf) {
                            DataError::Timeout(msg) => msg,
                            undecodable => undecodable.to_string(),
                        },
                    )),
                    status => Err(decode_error_payload(status, &self.read_buf)),
                })
            })();

            self.answered = exchange.is_ok();
            match exchange {
                Ok(Ok(handle)) => {
                    self.forwarded_grants
                        .insert(grant.job_id, (Arc::clone(grant), handle));
                    return Ok(handle);
                }
                Ok(Err(peer_err)) => {
                    if matches!(
                        peer_err,
                        DataError::InvalidFrame(_) | DataError::Draining(_)
                    ) {
                        self.disconnect();
                    }
                    return Err(peer_err);
                }
                Err(err) => {
                    self.disconnect();
                    let err = match err {
                        DataError::Io(_) => err,
                        other => DataError::Io(other.to_string()),
                    };
                    if attempt == 1 {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| DataError::Io("GrantPresentForwarded RPC failed".into())))
    }

    /// Forward an object operation under `grant`, presenting it via `Opcode::GrantPresentForwarded`
    /// on cache miss (or always when `!use_cache`) and attaching `FLAG_GRANT` plus the 4-byte
    /// connection-local handle to the forwarded op frame.
    fn call_granted_with_timeout(
        &mut self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
        read_timeout: Duration,
        grant: &Arc<ForwardedGrant>,
        use_cache: bool,
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        self.answered = false;
        let Some(total_len) = payload.len().checked_add(GRANT_HANDLE_LEN) else {
            return Err(DataError::InvalidFrame(
                "outgoing granted payload length overflow".into(),
            ));
        };
        if total_len > MAX_DATA_FRAME_LEN as usize {
            return Err(DataError::InvalidFrame(format!(
                "outgoing granted payload {total_len} exceeds max {MAX_DATA_FRAME_LEN}"
            )));
        }
        let retryable = is_retryable_opcode(opcode);
        let mut last_err = None;
        for attempt in 0..2 {
            if self.io.is_some()
                && !self.forwarded_grants.contains_key(&grant.job_id)
                && self.forwarded_grants.len() >= MAX_GRANTS_PER_CONNECTION
            {
                self.disconnect();
            }
            if let Err(e) = self.ensure_connected() {
                last_err = Some(match e {
                    DataError::Timeout(msg) => DataError::Io(msg),
                    e => e,
                });
                self.disconnect();
                if attempt == 0 {
                    continue;
                }
                break;
            }
            let cached_handle = if use_cache {
                self.forwarded_grants
                    .get(&grant.job_id)
                    .filter(|(cached, _)| {
                        cached.raw_bytes == grant.raw_bytes && cached.holder == grant.holder
                    })
                    .map(|&(_, handle)| handle)
            } else {
                None
            };
            let handle = match cached_handle {
                Some(h) => h,
                None => self.present_forwarded_grant(grant)?,
            };

            self.set_read_timeout(read_timeout);
            let sid = self.next_stream_id;
            self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
            let req_hdr = FrameHeader::request(opcode, flags | FLAG_GRANT, sid, total_len as u32);

            let io = self.io.as_mut().unwrap();
            let exchange = (|| -> Result<Result<(FrameHeader, Vec<u8>), DataError>, DataError> {
                io.write_all(&req_hdr.encode())?;
                if !payload.is_empty() {
                    io.write_all(payload)?;
                }
                io.write_all(&handle.to_le_bytes())?;
                io.flush()?;
                let Some(raw) = read_raw_frame(io, &mut self.read_buf)? else {
                    return Err(DataError::Io("peer closed connection".into()));
                };
                let hdr = raw.validate(true)?;
                Ok(match hdr.status {
                    StatusCode::Ok => Ok((hdr, self.read_buf.clone())),
                    StatusCode::Timeout => Err(DataError::Timeout(
                        match decode_error_payload(hdr.status, &self.read_buf) {
                            DataError::Timeout(msg) => msg,
                            undecodable => undecodable.to_string(),
                        },
                    )),
                    status => Err(decode_error_payload(status, &self.read_buf)),
                })
            })();

            self.answered = exchange.is_ok();
            match exchange {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(peer_err)) => {
                    if matches!(
                        peer_err,
                        DataError::InvalidFrame(_) | DataError::Draining(_)
                    ) {
                        self.disconnect();
                    }
                    return Err(peer_err);
                }
                Err(err) => {
                    self.disconnect();
                    if !retryable {
                        return Err(DataError::Timeout(format!(
                            "peer {} failed after the request was sent: {err}",
                            self.addr
                        )));
                    }
                    let err = match err {
                        DataError::Io(_) => err,
                        other => DataError::Io(other.to_string()),
                    };
                    if attempt == 1 {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| DataError::Io("peer granted RPC failed".into())))
    }
}

struct RegionHealthState {
    health: RegionHealth,
    consecutive_failures: u32,
}

struct RegionConnPool {
    addr: String,
    tls_config: Option<Arc<ClientConfig>>,
    server_name: ServerName<'static>,
    idle: Mutex<Vec<PersistentRpcConn>>,
    health: Mutex<RegionHealthState>,
    blackout_threshold: u32,
}

impl RegionConnPool {
    fn new(
        addr: String,
        blackout_threshold: u32,
        tls_config: Option<Arc<ClientConfig>>,
        server_name: ServerName<'static>,
    ) -> Self {
        Self {
            addr,
            tls_config,
            server_name,
            idle: Mutex::new(Vec::with_capacity(MAX_POOLED_CONNS_PER_REGION)),
            health: Mutex::new(RegionHealthState {
                health: RegionHealth::Healthy,
                consecutive_failures: 0,
            }),
            blackout_threshold: blackout_threshold.max(1),
        }
    }

    fn health(&self) -> RegionHealth {
        self.health.lock().unwrap_or_else(|e| e.into_inner()).health
    }

    fn clear_idle(&self) {
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn set_health(&self, health: RegionHealth) {
        {
            let mut st = self.health.lock().unwrap_or_else(|e| e.into_inner());
            st.health = health;
            st.consecutive_failures = match health {
                RegionHealth::Healthy | RegionHealth::Recovering => 0,
                RegionHealth::Degraded => st
                    .consecutive_failures
                    .max(1)
                    .min(self.blackout_threshold.saturating_sub(1).max(1)),
                RegionHealth::Blackout => self.blackout_threshold,
            };
        }
        if health == RegionHealth::Blackout {
            self.clear_idle();
        }
    }

    fn record_failure(&self) -> RegionHealth {
        self.record_failure_if(|_| true)
    }

    /// The peer's own Timeout answer is not a failed exchange for a Healthy or Degraded region.
    /// In any other state it counts as before.
    fn record_timeout_answer(&self) -> RegionHealth {
        self.record_failure_if(|health| {
            #[cfg(test)]
            if let Some(hook) = tests::AT_TIMEOUT_ANSWER.take() {
                hook();
            }
            !matches!(health, RegionHealth::Healthy | RegionHealth::Degraded)
        })
    }

    /// `counts` sees the health under the lock the failure is counted under.
    fn record_failure_if(&self, counts: impl FnOnce(RegionHealth) -> bool) -> RegionHealth {
        let new_health = {
            let mut st = self.health.lock().unwrap_or_else(|e| e.into_inner());
            if !counts(st.health) {
                return st.health;
            }
            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
            if st.health == RegionHealth::Blackout
                || st.consecutive_failures >= self.blackout_threshold
            {
                st.health = RegionHealth::Blackout;
            } else {
                st.health = RegionHealth::Degraded;
            }
            st.health
        };
        if new_health == RegionHealth::Blackout {
            self.clear_idle();
        }
        new_health
    }

    fn record_reachable(&self) -> RegionHealth {
        let mut st = self.health.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_failures = 0;
        if matches!(st.health, RegionHealth::Blackout | RegionHealth::Degraded) {
            st.health = RegionHealth::Recovering;
        }
        st.health
    }

    /// Record a non-timeout reply received from a forwarded RPC (`Ok` or a decoded non-connectivity
    /// peer error). Atomically resets counted failures and transitions `Degraded -> Recovering`
    /// under the health mutex. Never promotes out of `Blackout` (reserved for `probe_region` and
    /// explicit `set_health` overrides).
    fn record_forward_reply(&self) -> RegionHealth {
        let mut st = self.health.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if let Some(hook) = tests::AT_FORWARD_REPLY.take() {
            hook();
        }
        if st.health == RegionHealth::Degraded {
            st.consecutive_failures = 0;
            st.health = RegionHealth::Recovering;
        }
        st.health
    }

    fn complete_recovery(&self) -> RegionHealth {
        let mut st = self.health.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_failures = 0;
        if matches!(st.health, RegionHealth::Recovering | RegionHealth::Degraded) {
            st.health = RegionHealth::Healthy;
        }
        st.health
    }

    fn checkout(&self) -> PersistentRpcConn {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.pop().unwrap_or_else(|| {
            PersistentRpcConn::new(
                self.addr.clone(),
                self.tls_config.clone(),
                self.server_name.clone(),
            )
        })
    }

    fn checkin(&self, mut conn: PersistentRpcConn) {
        if !conn.is_connected() {
            return;
        }
        conn.set_read_timeout(PEER_IO_TIMEOUT);
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < MAX_POOLED_CONNS_PER_REGION {
            idle.push(conn);
        }
    }
}

/// Pool of persistent `RVDT` connections (up to 16 per remote region) for cross-region CRDT delta
/// synchronization and `Global` home-leader forwarding without head-of-line blocking.
pub struct RemoteRegionPool {
    regions: HashMap<String, Arc<RegionConnPool>>,
    cache_forwarded_grants: AtomicBool,
}

impl std::fmt::Debug for RemoteRegionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRegionPool")
            .field("regions", &self.regions.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl RemoteRegionPool {
    pub fn new(remote_regions: HashMap<String, String>) -> Self {
        Self::with_blackout_threshold(remote_regions, DEFAULT_BLACKOUT_FAILURE_THRESHOLD)
    }

    pub fn with_blackout_threshold(
        remote_regions: HashMap<String, String>,
        blackout_failure_threshold: u32,
    ) -> Self {
        Self::new_with_tls(remote_regions, blackout_failure_threshold, None, None)
    }

    /// Construct a [`RemoteRegionPool`] with optional TLS 1.3 / mTLS (`rvisor-infra-svid`)
    /// client credentials for cross-region links.
    pub fn new_with_tls(
        remote_regions: HashMap<String, String>,
        blackout_failure_threshold: u32,
        tls_config: Option<Arc<ClientConfig>>,
        server_name: Option<ServerName<'static>>,
    ) -> Self {
        let server_name = server_name.unwrap_or_else(default_tls_server_name);
        let mut regions = HashMap::with_capacity(remote_regions.len());
        for (name, addr) in remote_regions {
            regions.insert(
                name,
                Arc::new(RegionConnPool::new(
                    addr,
                    blackout_failure_threshold,
                    tls_config.clone(),
                    server_name.clone(),
                )),
            );
        }
        Self {
            regions,
            cache_forwarded_grants: AtomicBool::new(true),
        }
    }

    /// Enable or disable per-connection caching of `Opcode::GrantPresentForwarded` handles.
    /// Enabled by default; disabling forces a fresh `GrantPresentForwarded` before every
    /// forwarded granted operation (used by benchmarks comparing cached vs uncached forwarding).
    pub fn set_forwarded_grant_cache(&self, enabled: bool) {
        self.cache_forwarded_grants
            .store(enabled, Ordering::Relaxed);
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    pub fn region_names(&self) -> Vec<String> {
        self.regions.keys().cloned().collect()
    }

    pub fn has_region(&self, name: &str) -> bool {
        self.regions.contains_key(name)
    }

    /// Return the current [`RegionHealth`] of `region_name`, or `None` if not configured.
    pub fn region_health(&self, region_name: &str) -> Option<RegionHealth> {
        self.regions.get(region_name).map(|p| p.health())
    }

    /// Explicitly override the [`RegionHealth`] of `region_name` (returns `false` if unknown).
    pub fn set_region_health(&self, region_name: &str, health: RegionHealth) -> bool {
        if let Some(pool) = self.regions.get(region_name) {
            pool.set_health(health);
            true
        } else {
            false
        }
    }

    /// Mark a `Recovering` (or `Degraded`) peer as `Healthy` after full CRDT anti-entropy sync.
    pub fn complete_region_recovery(&self, region_name: &str) {
        if let Some(pool) = self.regions.get(region_name) {
            pool.complete_recovery();
        }
    }

    /// Probe `region_name` with an `Opcode::Ping` (bypassing the `Blackout` fast-fail gate) to
    /// detect liveness or recovery. Transitions `Healthy -> Degraded -> Blackout` on consecutive
    /// failures, and `Blackout`/`Degraded -> Recovering` when the peer responds again.
    pub fn probe_region(&self, region_name: &str) -> Result<RegionHealth, DataError> {
        let pool = self.regions.get(region_name).ok_or_else(|| {
            DataError::InvalidArgument(format!("unknown remote region '{region_name}'"))
        })?;
        let mut w = BinWriter::with_capacity(8);
        w.write_u64(0);
        let mut conn = pool.checkout();
        let res = conn.call_raw_with_timeout(Opcode::Ping, 0, w.as_slice(), PEER_IO_TIMEOUT);
        pool.checkin(conn);
        match res {
            Ok(_) => Ok(pool.record_reachable()),
            Err(err) => {
                if is_connectivity_error(&err) {
                    pool.record_failure();
                }
                Err(err)
            }
        }
    }

    fn forward_with_pool<F>(
        &self,
        region_name: &str,
        f: F,
    ) -> Result<(FrameHeader, Vec<u8>), DataError>
    where
        F: FnOnce(&mut PersistentRpcConn) -> Result<(FrameHeader, Vec<u8>), DataError>,
    {
        let pool = self.regions.get(region_name).ok_or_else(|| {
            DataError::InvalidArgument(format!("unknown remote region '{region_name}'"))
        })?;
        if pool.health() == RegionHealth::Blackout {
            return Err(DataError::Io(format!(
                "remote region '{region_name}' is in blackout"
            )));
        }
        let mut conn = pool.checkout();
        let res = f(&mut conn);
        let answered = conn.answered;
        let peer_timeout = answered && matches!(res, Err(DataError::Timeout(_)));
        let keep_conn = match &res {
            Ok(_) => pool.record_forward_reply() != RegionHealth::Blackout,
            Err(_) if peer_timeout => pool.record_timeout_answer() != RegionHealth::Blackout,
            Err(err) if is_connectivity_error(err) => {
                pool.record_failure() != RegionHealth::Blackout
            }
            Err(_) if answered => pool.record_forward_reply() != RegionHealth::Blackout,
            Err(_) => pool.health() != RegionHealth::Blackout,
        };
        if keep_conn {
            pool.checkin(conn);
        }
        res
    }

    /// Forward an arbitrary `RVDT` request frame to `region_name` using a pooled connection and
    /// per-call timeout derived from `wait_ms` (`max(5s, wait_ms + 5s)`).
    ///
    /// Fails fast without attempting to connect if `region_name` is currently in
    /// [`RegionHealth::Blackout`].
    pub fn forward_raw(
        &self,
        region_name: &str,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        let timeout = read_timeout_for_request(opcode, payload);
        self.forward_with_pool(region_name, |conn| {
            conn.call_raw_with_timeout(opcode, flags, payload, timeout)
        })
    }

    /// Forward a grant-authorized `RVDT` request frame to `region_name`, presenting the signed
    /// grant via `Opcode::GrantPresentForwarded` (cached per pooled connection unless disabled)
    /// so the home region independently verifies signature, holder, scope, and its own fence.
    pub(crate) fn forward_granted(
        &self,
        region_name: &str,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
        grant: &Arc<ForwardedGrant>,
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        let timeout = read_timeout_for_request(opcode, payload);
        let use_cache = self.cache_forwarded_grants.load(Ordering::Relaxed);
        self.forward_with_pool(region_name, |conn| {
            conn.call_granted_with_timeout(opcode, flags, payload, timeout, grant, use_cache)
        })
    }

    /// Push a batch of `Dict` LWW-Element-Map CRDT deltas to `region_name`.
    pub fn send_dict_delta(
        &self,
        region_name: &str,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        deltas: &[DictDeltaEntry],
    ) -> Result<u32, DataError> {
        let mut w = BinWriter::with_capacity(256 + deltas.len() * 64);
        w.write_str(namespace);
        w.write_str(name);
        w.write_u32(source_region_id);
        w.write_u32(deltas.len() as u32);
        for d in deltas {
            w.write_bytes(&d.key);
            w.write_u8(u8::from(d.deleted));
            w.write_u64(d.hlc_ms);
            w.write_u32(d.logical);
            w.write_u32(d.region_id);
            w.write_bytes(&d.value);
        }
        let (_hdr, resp) = self.forward_raw(region_name, Opcode::SyncDictDelta, 0, w.as_slice())?;
        let mut r = BinReader::new(&resp);
        let merged = r.read_u32()?;
        r.finish()?;
        Ok(merged)
    }

    /// Push PN-Counter CRDT slots to `region_name`.
    pub fn send_counter_delta(
        &self,
        region_name: &str,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        slots: &[CounterDeltaSlot],
    ) -> Result<i64, DataError> {
        let mut w = BinWriter::with_capacity(128 + slots.len() * 20);
        w.write_str(namespace);
        w.write_str(name);
        w.write_u32(source_region_id);
        w.write_u32(slots.len() as u32);
        for s in slots {
            w.write_u32(s.region_id);
            w.write_u64(s.pos);
            w.write_u64(s.neg);
        }
        let (_hdr, resp) =
            self.forward_raw(region_name, Opcode::SyncCounterDelta, 0, w.as_slice())?;
        let mut r = BinReader::new(&resp);
        let merged_value = r.read_i64()?;
        r.finish()?;
        Ok(merged_value)
    }
}

#[cfg(test)]
mod tests;
