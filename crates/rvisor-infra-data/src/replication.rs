//! Cross-region client pool (`SyncDictDelta`, `SyncCounterDelta`, and `Global` home-region
//! forwarding). Replication within a region is Raft (`crate::raft_log`).

use std::collections::HashMap;
use std::io::Write;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;

use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinReader, BinWriter, CounterDeltaSlot, DictDeltaEntry, FLAG_GRANT, FrameHeader,
    MAX_DATA_FRAME_LEN, Opcode, decode_error_payload, read_raw_frame, write_frame,
};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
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
            answered: false,
        }
    }

    fn is_connected(&self) -> bool {
        self.io.is_some()
    }

    fn disconnect(&mut self) {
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
        Self { regions }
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
        let pool = self.regions.get(region_name).ok_or_else(|| {
            DataError::InvalidArgument(format!("unknown remote region '{region_name}'"))
        })?;
        if pool.health() == RegionHealth::Blackout {
            return Err(DataError::Io(format!(
                "remote region '{region_name}' is in blackout"
            )));
        }
        let timeout = read_timeout_for_request(opcode, payload);
        let mut conn = pool.checkout();
        let res = conn.call_raw_with_timeout(opcode, flags, payload, timeout);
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
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use crate::proto::encode_error_payload;

    thread_local! {
        pub(super) static AT_TIMEOUT_ANSWER: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        pub(super) static AT_FORWARD_REPLY: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    /// What the scripted peer does with a connection once it has read one request.
    enum Answer {
        Close,
        Send(Vec<u8>),
        Hold(Duration),
    }

    /// Serves one connection per answer, in order; joins to the number of requests it read.
    fn scripted_peer(answers: Vec<Answer>) -> (String, thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = thread::spawn(move || {
            let mut requests = 0;
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                if matches!(read_raw_frame(&mut stream, &mut buf), Ok(Some(_))) {
                    requests += 1;
                }
                match answer {
                    Answer::Close => {}
                    Answer::Send(bytes) => stream.write_all(&bytes).unwrap(),
                    Answer::Hold(for_how_long) => thread::sleep(for_how_long),
                }
            }
            requests
        });
        (addr, peer)
    }

    fn frame(opcode: Opcode, status: StatusCode, payload: &[u8]) -> Vec<u8> {
        let mut bytes = FrameHeader::response(opcode, status, 1, payload.len() as u32)
            .encode()
            .to_vec();
        bytes.extend_from_slice(payload);
        bytes
    }

    fn error_frame(opcode: Opcode, err: &DataError) -> Vec<u8> {
        let mut w = BinWriter::new();
        encode_error_payload(err, &mut w);
        frame(opcode, err.status_code(), w.as_slice())
    }

    fn call(addr: &str, opcode: Opcode, read_timeout: Duration) -> Result<Vec<u8>, DataError> {
        let mut conn = PersistentRpcConn::new(addr.to_owned(), None, default_tls_server_name());
        conn.call_raw_with_timeout(opcode, 0, &1u64.to_le_bytes(), read_timeout)
            .map(|(_, body)| body)
    }

    #[test]
    fn a_write_that_fails_after_it_was_sent_is_timeout_and_is_sent_once() {
        let ok = frame(Opcode::CounterAdd, StatusCode::Ok, &7i64.to_le_bytes());
        let cut_header = ok[..10].to_vec();
        let cut_payload = ok[..ok.len() - 3].to_vec();
        for (what, answer, read_timeout) in [
            ("closed", Answer::Close, PEER_IO_TIMEOUT),
            ("header cut", Answer::Send(cut_header), PEER_IO_TIMEOUT),
            ("payload cut", Answer::Send(cut_payload), PEER_IO_TIMEOUT),
            (
                "no answer in time",
                Answer::Hold(Duration::from_millis(400)),
                Duration::from_millis(50),
            ),
        ] {
            let (addr, peer) = scripted_peer(vec![answer]);
            let err = call(&addr, Opcode::CounterAdd, read_timeout).unwrap_err();
            assert!(
                matches!(err, DataError::Timeout(_)) && err.outcome_unknown(),
                "{what}: {err:?}"
            );
            assert_eq!(peer.join().unwrap(), 1, "{what}: sent once");
        }
    }

    #[test]
    fn a_write_that_was_never_sent_is_not_timeout() {
        let no_socket = std::env::temp_dir().join(format!("rvisor-no-peer-{}", std::process::id()));
        let addr = format!("unix://{}", no_socket.display());
        let err = call(&addr, Opcode::CounterAdd, PEER_IO_TIMEOUT).unwrap_err();
        assert!(matches!(err, DataError::Io(_)), "{err:?}");

        let mut conn = PersistentRpcConn::new(addr, None, default_tls_server_name());
        let too_long = vec![0u8; MAX_DATA_FRAME_LEN as usize + 1];
        let err = conn
            .call_raw_with_timeout(Opcode::CounterAdd, 0, &too_long, PEER_IO_TIMEOUT)
            .unwrap_err();
        assert!(matches!(err, DataError::InvalidFrame(_)), "{err:?}");
    }

    #[test]
    fn the_peers_own_refusal_of_a_write_is_passed_on() {
        for refusal in [
            DataError::InvalidArgument("no".into()),
            DataError::InvalidFrame("bad".into()),
            DataError::Timeout("proposal".into()),
        ] {
            let (addr, peer) = scripted_peer(vec![Answer::Send(error_frame(
                Opcode::CounterAdd,
                &refusal,
            ))]);
            let err = call(&addr, Opcode::CounterAdd, PEER_IO_TIMEOUT).unwrap_err();
            assert_eq!(err.status_code(), refusal.status_code(), "{err:?}");
            assert_eq!(err.to_string(), refusal.to_string());
            assert_eq!(peer.join().unwrap(), 1);
        }
    }

    /// Answers one request per scripted answer, on as many connections as the caller opens: a
    /// connection stays open after `Send`. Reports the number of requests it read.
    fn conversing_peer(script: Vec<Answer>) -> (String, mpsc::Receiver<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (done, requests_read) = mpsc::channel();
        thread::spawn(move || {
            let mut script = script.into_iter();
            let mut requests = 0;
            let mut buf = Vec::new();
            'connections: loop {
                let (mut stream, _) = listener.accept().unwrap();
                while let Ok(Some(request)) = read_raw_frame(&mut stream, &mut buf) {
                    requests += 1;
                    let sent = if let Some(Answer::Send(mut bytes)) = script.next() {
                        bytes[12..20].copy_from_slice(&request.stream_id.to_le_bytes());
                        stream.write_all(&bytes).unwrap();
                        true
                    } else {
                        false
                    };
                    if script.len() == 0 {
                        break 'connections;
                    }
                    if !sent {
                        break;
                    }
                }
            }
            let _ = done.send(requests);
        });
        (addr, requests_read)
    }

    fn pool_of_one(addr: String) -> RemoteRegionPool {
        RemoteRegionPool::with_blackout_threshold(HashMap::from([("home".to_owned(), addr)]), 3)
    }

    fn forward_add(pool: &RemoteRegionPool) -> DataError {
        let mut add = 1u64.to_le_bytes().to_vec();
        add.extend_from_slice(&1i64.to_le_bytes());
        pool.forward_raw("home", Opcode::CounterAdd, 0, &add)
            .unwrap_err()
    }

    fn timeout_reply() -> Answer {
        Answer::Send(error_frame(
            Opcode::CounterAdd,
            &DataError::Timeout("proposal".into()),
        ))
    }

    const PEER_DONE: Duration = Duration::from_secs(5);

    #[test]
    fn a_peers_own_timeout_reply_does_not_count_towards_blackout() {
        let (addr, requests_read) = conversing_peer((0..4).map(|_| timeout_reply()).collect());
        let pool = pool_of_one(addr);
        for _ in 0..4 {
            let err = forward_add(&pool);
            assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
            assert_eq!(pool.region_health("home"), Some(RegionHealth::Healthy));
        }
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(4));
    }

    #[test]
    fn a_peers_timeout_reply_neither_counts_nor_clears_failed_exchanges() {
        let (addr, requests_read) = conversing_peer(vec![
            Answer::Close,
            timeout_reply(),
            Answer::Close,
            timeout_reply(),
            Answer::Close,
        ]);
        let pool = pool_of_one(addr);
        for health in [
            RegionHealth::Degraded,
            RegionHealth::Degraded,
            RegionHealth::Degraded,
            RegionHealth::Degraded,
            RegionHealth::Blackout,
        ] {
            let err = forward_add(&pool);
            assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
            assert_eq!(pool.region_health("home"), Some(health));
        }
        let refused = forward_add(&pool);
        assert!(
            matches!(refused, DataError::Io(ref msg) if msg.contains("is in blackout")),
            "{refused:?}"
        );
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(5));
    }

    #[test]
    fn a_recovering_regions_timeout_reply_still_counts() {
        let (addr, requests_read) =
            conversing_peer(vec![timeout_reply(), Answer::Close, Answer::Close]);
        let pool = pool_of_one(addr);
        assert!(pool.set_region_health("home", RegionHealth::Recovering));
        for health in [
            RegionHealth::Degraded,
            RegionHealth::Degraded,
            RegionHealth::Blackout,
        ] {
            let err = forward_add(&pool);
            assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
            assert_eq!(pool.region_health("home"), Some(health));
        }
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(3));
    }

    /// Health, counted failures and idle connections of the one region.
    fn region_state(pool: &RemoteRegionPool) -> (RegionHealth, u32, usize) {
        let region = &pool.regions["home"];
        let failures = region.health.lock().unwrap().consecutive_failures;
        (region.health(), failures, region.idle.lock().unwrap().len())
    }

    #[test]
    fn a_forwarded_timeout_reply_that_arrives_in_blackout_counts_and_drops_its_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (holding, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let mut buf = Vec::new();
            let (mut first, _) = listener.accept().unwrap();
            let request = read_raw_frame(&mut first, &mut buf).unwrap().unwrap();
            let _ = holding.send(());
            for _ in 0..3 {
                let (mut lost, _) = listener.accept().unwrap();
                let _ = read_raw_frame(&mut lost, &mut buf);
            }
            let _ = released.recv_timeout(PEER_DONE);
            let Answer::Send(mut bytes) = timeout_reply() else {
                unreachable!()
            };
            bytes[12..20].copy_from_slice(&request.stream_id.to_le_bytes());
            first.write_all(&bytes).unwrap();
        });
        let pool = Arc::new(pool_of_one(addr));
        let late = {
            let pool = pool.clone();
            thread::spawn(move || forward_add(&pool))
        };
        let peer_holds = held.recv_timeout(PEER_DONE);
        for _ in 0..3 {
            forward_add(&pool);
        }
        let before = region_state(&pool);
        let _ = release.send(());
        let err = late.join().unwrap();
        assert!(
            peer_holds.is_ok(),
            "the peer did not read the first request"
        );
        assert_eq!(before, (RegionHealth::Blackout, 3, 0));
        assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
        assert_eq!(region_state(&pool), (RegionHealth::Blackout, 4, 0));
        peer.join().unwrap();
    }

    #[test]
    fn a_forwarded_timeout_reply_is_classified_under_the_health_lock() {
        let (addr, requests_read) = conversing_peer(vec![timeout_reply()]);
        let pool = Arc::new(pool_of_one(addr));
        assert!(pool.set_region_health("home", RegionHealth::Recovering));
        let (reached, at_decision) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let forwarding = {
            let pool = pool.clone();
            thread::spawn(move || {
                AT_TIMEOUT_ANSWER.set(Some(Box::new(move || {
                    let _ = reached.send(());
                    let _ = held.recv_timeout(PEER_DONE);
                })));
                forward_add(&pool)
            })
        };
        let deciding = at_decision.recv_timeout(PEER_DONE);
        let locked = matches!(
            pool.regions["home"].health.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        let _ = release.send(());
        let err = forwarding.join().unwrap();
        assert!(deciding.is_ok(), "the forward did not classify its answer");
        assert!(locked, "the decision was taken outside the health lock");
        assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
        assert_eq!(region_state(&pool), (RegionHealth::Degraded, 1, 1));
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(1));
    }

    #[test]
    fn timeout_replies_after_a_completed_recovery_leave_the_region_healthy() {
        let pool = RegionConnPool::new("127.0.0.1:0".into(), 3, None, default_tls_server_name());
        pool.set_health(RegionHealth::Recovering);
        assert_eq!(pool.complete_recovery(), RegionHealth::Healthy);
        for _ in 0..3 {
            assert_eq!(pool.record_timeout_answer(), RegionHealth::Healthy);
        }
    }

    #[test]
    fn a_draining_reply_counts_towards_blackout() {
        let draining = || {
            Answer::Send(error_frame(
                Opcode::CounterAdd,
                &DataError::Draining("leaving".into()),
            ))
        };
        let (addr, requests_read) = conversing_peer(vec![draining(), draining(), draining()]);
        let pool = pool_of_one(addr);
        for health in [
            RegionHealth::Degraded,
            RegionHealth::Degraded,
            RegionHealth::Blackout,
        ] {
            let err = forward_add(&pool);
            assert!(matches!(err, DataError::Draining(_)), "{err:?}");
            assert_eq!(pool.region_health("home"), Some(health));
        }
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(3));
    }

    #[test]
    fn a_read_is_retried_once_whatever_cut_the_answer() {
        let ok = frame(Opcode::CounterGet, StatusCode::Ok, &7i64.to_le_bytes());
        let cut = || Answer::Send(ok[..10].to_vec());

        let (addr, peer) = scripted_peer(vec![cut(), Answer::Send(ok.clone())]);
        let body = call(&addr, Opcode::CounterGet, PEER_IO_TIMEOUT).unwrap();
        assert_eq!(body, 7i64.to_le_bytes());
        assert_eq!(peer.join().unwrap(), 2);

        let (addr, peer) = scripted_peer(vec![cut(), Answer::Close]);
        let err = call(&addr, Opcode::CounterGet, PEER_IO_TIMEOUT).unwrap_err();
        assert!(
            matches!(err, DataError::Io(_)) && is_connectivity_error(&err),
            "{err:?}"
        );
        assert_eq!(peer.join().unwrap(), 2);
    }

    #[test]
    fn a_request_that_moves_a_cursor_is_not_retried() {
        assert!(!is_retryable_opcode(Opcode::RingSeek));
        assert!(!is_retryable_opcode(Opcode::RingFetch));
    }

    #[test]
    fn a_forwarded_ok_reply_that_arrives_in_blackout_does_not_undo_blackout_or_pool_its_connection()
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (holding, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let mut buf = Vec::new();
            let (mut first, _) = listener.accept().unwrap();
            let request = read_raw_frame(&mut first, &mut buf).unwrap().unwrap();
            let _ = holding.send(());
            for _ in 0..3 {
                let (mut lost, _) = listener.accept().unwrap();
                let _ = read_raw_frame(&mut lost, &mut buf);
            }
            let _ = released.recv_timeout(PEER_DONE);
            let mut ok = frame(Opcode::CounterAdd, StatusCode::Ok, &7i64.to_le_bytes());
            ok[12..20].copy_from_slice(&request.stream_id.to_le_bytes());
            first.write_all(&ok).unwrap();
        });
        let pool = Arc::new(pool_of_one(addr));
        let late = {
            let pool = pool.clone();
            thread::spawn(move || {
                let mut add = 1u64.to_le_bytes().to_vec();
                add.extend_from_slice(&1i64.to_le_bytes());
                pool.forward_raw("home", Opcode::CounterAdd, 0, &add)
            })
        };
        let peer_holds = held.recv_timeout(PEER_DONE);
        for _ in 0..3 {
            let _ = forward_add(&pool);
        }
        let before = region_state(&pool);
        let _ = release.send(());
        let res = late.join().unwrap();
        assert!(
            peer_holds.is_ok(),
            "the peer did not read the first request"
        );
        assert_eq!(before, (RegionHealth::Blackout, 3, 0));
        assert!(res.is_ok(), "expected Ok reply, got {res:?}");
        assert_eq!(region_state(&pool), (RegionHealth::Blackout, 3, 0));
        peer.join().unwrap();
    }

    #[test]
    fn a_forwarded_ok_reply_on_degraded_promotes_under_the_health_lock() {
        let ok_reply = || {
            Answer::Send(frame(
                Opcode::CounterAdd,
                StatusCode::Ok,
                &7i64.to_le_bytes(),
            ))
        };
        let (addr, requests_read) = conversing_peer(vec![Answer::Close, Answer::Close, ok_reply()]);
        let pool = Arc::new(pool_of_one(addr));
        for _ in 0..2 {
            let _ = forward_add(&pool);
        }
        assert_eq!(region_state(&pool), (RegionHealth::Degraded, 2, 0));

        let (reached, at_decision) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let forwarding = {
            let pool = pool.clone();
            thread::spawn(move || {
                AT_FORWARD_REPLY.set(Some(Box::new(move || {
                    let _ = reached.send(());
                    let _ = held.recv_timeout(PEER_DONE);
                })));
                let mut add = 1u64.to_le_bytes().to_vec();
                add.extend_from_slice(&1i64.to_le_bytes());
                pool.forward_raw("home", Opcode::CounterAdd, 0, &add)
            })
        };
        let deciding = at_decision.recv_timeout(PEER_DONE);
        let locked = matches!(
            pool.regions["home"].health.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        let _ = release.send(());
        let res = forwarding.join().unwrap();
        assert!(
            deciding.is_ok(),
            "the forward did not classify its Ok reply"
        );
        assert!(
            locked,
            "the Degraded -> Recovering transition ran outside the health lock"
        );
        assert!(res.is_ok(), "expected Ok reply, got {res:?}");
        assert_eq!(region_state(&pool), (RegionHealth::Recovering, 0, 1));
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(3));
    }

    #[test]
    fn probe_region_still_promotes_blackout_to_recovering() {
        let ping_ok = Answer::Send(frame(Opcode::Ping, StatusCode::Ok, &0u64.to_le_bytes()));
        let (addr, requests_read) = conversing_peer(vec![ping_ok]);
        let pool = pool_of_one(addr);
        assert!(pool.set_region_health("home", RegionHealth::Blackout));
        assert_eq!(region_state(&pool), (RegionHealth::Blackout, 3, 0));
        let health = pool.probe_region("home").expect("probe succeeds");
        assert_eq!(health, RegionHealth::Recovering);
        assert_eq!(region_state(&pool), (RegionHealth::Recovering, 0, 1));
        assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(1));
    }
}
