//! Multi-endpoint `RVDT` v2 upstream relay (`SocketDataUpstreamRelay`) with Raft leader failover,
//! SSRF-guarded `NotLeader` redirects, strict non-idempotent write safety, and optional X.509-SVID
//! mTLS 1.3 transport.
//!
//! Wire format follows `crates/rvisor-infra-data/WIRE_PROTOCOL.md` directly (zero runtime
//! dependency on `rvisor-infra-data`):
//! - 24-byte little-endian header:
//!   - `[0..4]`   magic `*b"RVDT"`
//!   - `[4..6]`   version `u16` (`1`)
//!   - `[6..8]`   flags `u16` (`FLAG_RESPONSE = 0x0001`)
//!   - `[8..10]`  opcode `u16`
//!   - `[10..12]` status `u16` (`0 = Ok`, `18 = NotLeader`, `20 = Draining`)
//!   - `[12..20]` stream_id `u64`
//!   - `[20..24]` payload_len `u32` (`<= 16 MiB`)

use std::collections::HashSet;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::net::{RecvFlags, recv};
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;

use rvisor_protocol::JobId;

use crate::daemon::UpstreamDataRelay;
use crate::error::WorkerDataError;

/// `RVDT` v2 wire magic bytes.
pub const RVDT_MAGIC: [u8; 4] = rvisor_protocol::wire::rvdt::DATA_FRAME_MAGIC;

/// `RVDT` v2 wire protocol version.
pub const RVDT_VERSION: u16 = rvisor_protocol::wire::rvdt::DATA_PROTO_VERSION;

/// Fixed `RVDT` v2 frame header size in bytes.
pub const RVDT_HEADER_LEN: usize = rvisor_protocol::wire::rvdt::FRAME_HEADER_LEN;

/// Maximum permitted `RVDT` v2 frame payload length (16 MiB), checked before allocation.
pub const MAX_RVDT_FRAME_LEN: usize = rvisor_protocol::wire::rvdt::MAX_DATA_FRAME_LEN as usize;

/// `RVDT` header flag indicating a response frame (`0` = request, `1` = response).
pub const RVDT_FLAG_RESPONSE: u16 = rvisor_protocol::wire::rvdt::FLAG_RESPONSE;
const RVDT_FLAG_STREAM_END: u16 = rvisor_protocol::wire::rvdt::FLAG_STREAM_END;
const RVDT_FLAG_GRANT: u16 = rvisor_protocol::wire::rvdt::FLAG_GRANT;
const RVDT_KNOWN_FLAGS: u16 = rvisor_protocol::wire::rvdt::KNOWN_FLAGS_MASK;
const RVDT_STATUS_FENCING_TOKEN_STALE: u16 =
    rvisor_protocol::wire::rvdt::STATUS_FENCING_TOKEN_STALE;

/// `RVDT` status code `NotLeader` (payload: `leader_addr: str, msg: str`; request not applied).
pub const RVDT_STATUS_NOT_LEADER: u16 = rvisor_protocol::wire::rvdt::STATUS_NOT_LEADER;

/// `RVDT` status code `Draining` (payload: `msg: str`; request not applied).
pub const RVDT_STATUS_DRAINING: u16 = rvisor_protocol::wire::rvdt::STATUS_DRAINING;

/// `RVDT` opcode `Ping`, which the unsolicited drain notice carries with stream id `0`.
const RVDT_OPCODE_PING: u16 = rvisor_protocol::wire::rvdt::OP_PING;
/// `RVDT` opcode `GrantPresent`, never permitted from untrusted relayed RVDR peers.
const RVDT_OPCODE_GRANT_PRESENT: u16 = rvisor_protocol::wire::rvdt::OP_GRANT_PRESENT;

/// Default per-request socket read/write timeout.
pub const DEFAULT_UPSTREAM_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Default TCP connect + TLS 1.3 handshake timeout.
pub const DEFAULT_UPSTREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default overall time budget for Raft leader election / redirect failover.
pub const DEFAULT_UPSTREAM_FAILOVER_TIMEOUT: Duration = Duration::from_secs(3);

/// Default maximum redirect / failover hops per request.
pub const DEFAULT_MAX_REDIRECT_HOPS: usize = 12;

/// Maximum idle connections retained in the upstream pool.
const MAX_POOLED_CONNECTIONS: usize = 16;

/// How long to avoid following `NotLeader` hints back to a node that just refused connect or
/// answered `Draining` (gives the remaining Raft members time to finish electing a successor).
const ENDPOINT_AVOID_DURATION: Duration = Duration::from_secs(1);

const ALERT_FLUSH_TIMEOUT: Duration = Duration::from_millis(200);

/// Returns `true` ONLY for strictly read-only / idempotent `RVDT` v2 opcodes that are safe to
/// retry on another endpoint if a connection fails AFTER request bytes were written.
///
/// Fail-safe default: every opcode not in this explicit allowlist (all mutating operations and any
/// unknown/future opcodes) returns `false`.
pub const fn is_idempotent_read_opcode(opcode: u16) -> bool {
    matches!(
        opcode,
        0x0001 // Hello
            | 0x0002 // Ping
            | 0x0008 // ListObjects
            | 0x000A // BlobRoots
            | 0x0104 // RingStats
            | 0x0206 // QueueStats
            | 0x0301 // DictGet
            | 0x0305 // DictKeys
            | 0x0307 // DictLen
            | 0x0402 // CounterGet
            | 0x0504 // LockCheck
            | 0x0602 // FutureAwait
    )
}

/// Opcodes that change nothing: [`is_idempotent_read_opcode`] and four reads that are not
/// retried. An unusable answer to one of them is a protocol error, not an unknown outcome.
pub const fn is_pure_read_opcode(opcode: u16) -> bool {
    is_idempotent_read_opcode(opcode)
        || matches!(
            opcode,
            0x000C // OpenObject
                | 0x000D // ObjectScan
                | 0x0207 // QueuePeek
                | 0x0309 // DictScan
        )
}

/// Configured upstream `rvisor-infra-data` endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum UpstreamEndpoint {
    /// TCP `host:port` endpoint (plaintext or mTLS 1.3).
    Tcp(String),
    /// Local Unix domain socket endpoint (plaintext only).
    Unix(PathBuf),
}

impl UpstreamEndpoint {
    /// Parses a single endpoint specification (`host:port`, `tcp://host:port`, or `unix:///path`).
    pub fn parse(spec: &str) -> Result<Self, WorkerDataError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "upstream data endpoint must not be empty".into(),
            ));
        }
        if let Some(rest) = trimmed.strip_prefix("unix://") {
            if rest.is_empty() {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "invalid upstream endpoint {spec:?}: unix:// path must not be empty"
                )));
            }
            return Ok(Self::Unix(PathBuf::from(rest)));
        }
        let tcp_addr = if let Some(rest) = trimmed.strip_prefix("tcp://") {
            rest
        } else if trimmed.contains("://") {
            return Err(WorkerDataError::InvalidConfig(format!(
                "unsupported upstream endpoint scheme in {spec:?}: expected host:port, tcp://host:port, or unix:///path"
            )));
        } else {
            trimmed
        };
        validate_tcp_host_port(tcp_addr, spec)?;
        Ok(Self::Tcp(tcp_addr.to_owned()))
    }
}

impl fmt::Display for UpstreamEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "tcp://{addr}"),
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

fn validate_tcp_host_port(addr: &str, raw: &str) -> Result<(), WorkerDataError> {
    if addr.is_empty() || addr.chars().any(char::is_whitespace) {
        return Err(WorkerDataError::InvalidConfig(format!(
            "invalid TCP upstream endpoint {raw:?}"
        )));
    }
    let Some((host, port_str)) = addr.rsplit_once(':') else {
        return Err(WorkerDataError::InvalidConfig(format!(
            "invalid TCP upstream endpoint {raw:?}: expected <host>:<port>"
        )));
    };
    if host.is_empty() {
        return Err(WorkerDataError::InvalidConfig(format!(
            "invalid TCP upstream endpoint {raw:?}: host must not be empty"
        )));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        WorkerDataError::InvalidConfig(format!(
            "invalid TCP upstream endpoint {raw:?}: invalid port {port_str:?}"
        ))
    })?;
    if port == 0 {
        return Err(WorkerDataError::InvalidConfig(format!(
            "invalid TCP upstream endpoint {raw:?}: port must be non-zero"
        )));
    }
    Ok(())
}

/// Parses one or more `--data-addr` values (each optionally comma-separated), trimming whitespace,
/// rejecting empty entries or unsupported schemes, and deduplicating while preserving order.
pub fn parse_endpoint_list(specs: &[String]) -> Result<Vec<UpstreamEndpoint>, WorkerDataError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for spec in specs {
        for part in spec.split(',') {
            let ep = UpstreamEndpoint::parse(part)?;
            if seen.insert(ep.clone()) {
                out.push(ep);
            }
        }
    }
    if out.is_empty() {
        return Err(WorkerDataError::InvalidConfig(
            "at least one upstream --data-addr endpoint is required".into(),
        ));
    }
    Ok(out)
}

#[derive(Clone)]
struct TlsClientParams {
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
}

enum UpstreamConn {
    PlainTcp(TcpStream),
    TlsTcp(Box<StreamOwned<ClientConnection, TcpStream>>),
    Unix(UnixStream),
}

impl UpstreamConn {
    /// Whether an idle connection can carry another request: still open, with nothing waiting
    /// to be read. An upstream that closed it (a restart) shows as end of file, and bytes nobody
    /// asked for (the drain notice, a TLS alert) leave it just as unusable. rustls may have
    /// decrypted such bytes along with the last reply, or seen the session closed, and then the
    /// socket shows nothing.
    fn is_idle_and_open(&mut self) -> bool {
        if let Self::TlsTcp(s) = self {
            let buffered = s.conn.reader().into_first_chunk();
            if !matches!(buffered, Err(err) if err.kind() == io::ErrorKind::WouldBlock) {
                return false;
            }
        }
        let fd = match &*self {
            Self::PlainTcp(s) => s.as_fd(),
            Self::TlsTcp(s) => s.sock.as_fd(),
            Self::Unix(s) => s.as_fd(),
        };
        let mut byte = [0u8; 1];
        matches!(
            recv(fd, &mut byte[..], RecvFlags::PEEK | RecvFlags::DONTWAIT),
            Err(Errno::AGAIN)
        )
    }

    fn set_io_timeout(&self, timeout: Duration) -> io::Result<()> {
        match self {
            Self::PlainTcp(s) => {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))
            }
            Self::TlsTcp(s) => {
                s.sock.set_read_timeout(Some(timeout))?;
                s.sock.set_write_timeout(Some(timeout))
            }
            Self::Unix(s) => {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))
            }
        }
    }

    fn writer(&mut self) -> &mut dyn Write {
        match self {
            Self::PlainTcp(s) => s,
            Self::TlsTcp(s) => s,
            Self::Unix(s) => s,
        }
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Self::PlainTcp(s) => s.read_exact(buf),
            Self::TlsTcp(s) => s.read_exact(buf),
            Self::Unix(s) => s.read_exact(buf),
        }
    }
}

struct PooledConn {
    endpoint_idx: usize,
    conn: UpstreamConn,
}

/// Multi-endpoint `RVDT` v2 upstream relay implementing [`UpstreamDataRelay`].
///
/// Features:
/// - Pooled TCP / Unix / mTLS 1.3 connections across a Raft cluster endpoint list.
/// - Automatic Raft leader discovery and failover on `NotLeader` (`status == 18`), `Draining`
///   (`status == 20`), and pre-write connect/handshake failures.
/// - SSRF guard: `NotLeader` `leader_addr` hints are followed ONLY when they match a pre-configured
///   endpoint in `endpoints`.
/// - Strict non-idempotent write safety: if an I/O error occurs AFTER request bytes were written to
///   the socket, only opcodes in [`is_idempotent_read_opcode`] are retried; all mutating and unknown
///   opcodes fail closed immediately so a write can never be duplicated across a leader crash.
///   Such a failure is [`WorkerDataError::UpstreamOutcomeUnknown`] once the whole request was
///   written (the upstream may have applied it), and [`WorkerDataError::UpstreamUnavailable`]
///   when the write itself failed or no connection was made (it cannot have).
pub struct SocketDataUpstreamRelay {
    endpoints: Vec<UpstreamEndpoint>,
    preferred_idx: AtomicUsize,
    tls: Option<TlsClientParams>,
    io_timeout: Duration,
    handshake_timeout: Duration,
    failover_timeout: Duration,
    max_redirect_hops: usize,
    pool_epoch: AtomicU64,
    pool: Mutex<Vec<PooledConn>>,
    avoid_until: Mutex<Vec<Option<Instant>>>,
}

impl fmt::Debug for SocketDataUpstreamRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocketDataUpstreamRelay")
            .field("endpoints", &self.endpoints)
            .field("preferred_idx", &self.preferred_leader_index())
            .field("is_tls", &self.is_tls())
            .field("io_timeout", &self.io_timeout)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("failover_timeout", &self.failover_timeout)
            .field("max_redirect_hops", &self.max_redirect_hops)
            .finish()
    }
}

impl SocketDataUpstreamRelay {
    /// Creates a new upstream relay configured with one or more `rvisor-infra-data` endpoints.
    pub fn new_cluster(endpoints: Vec<UpstreamEndpoint>) -> Result<Self, WorkerDataError> {
        if endpoints.is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "SocketDataUpstreamRelay requires at least one upstream endpoint".into(),
            ));
        }
        let avoid_len = endpoints.len();
        Ok(Self {
            endpoints,
            preferred_idx: AtomicUsize::new(0),
            tls: None,
            io_timeout: DEFAULT_UPSTREAM_IO_TIMEOUT,
            handshake_timeout: DEFAULT_UPSTREAM_HANDSHAKE_TIMEOUT,
            failover_timeout: DEFAULT_UPSTREAM_FAILOVER_TIMEOUT,
            max_redirect_hops: DEFAULT_MAX_REDIRECT_HOPS,
            pool_epoch: AtomicU64::new(0),
            pool: Mutex::new(Vec::new()),
            avoid_until: Mutex::new(vec![None; avoid_len]),
        })
    }

    /// Sets the per-request socket read/write I/O timeout.
    pub fn with_io_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    /// Sets the TCP connect and TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Sets the overall time budget for Raft leader failover / election retries.
    pub fn with_failover_timeout(mut self, timeout: Duration) -> Self {
        self.failover_timeout = timeout;
        self
    }

    /// Sets the maximum number of redirect / failover hops per forwarded request.
    pub fn with_max_redirect_hops(mut self, hops: usize) -> Self {
        self.max_redirect_hops = hops;
        self
    }

    /// Enables X.509-SVID mTLS 1.3 on all upstream connections.
    ///
    /// **Fail-closed:** returns [`WorkerDataError::InvalidConfig`] if any configured endpoint is
    /// `UpstreamEndpoint::Unix(_)` (mTLS 1.3 is TCP-only).
    pub fn with_tls_config(
        mut self,
        tls_config: Arc<ClientConfig>,
        server_name: ServerName<'static>,
    ) -> Result<Self, WorkerDataError> {
        if self
            .endpoints
            .iter()
            .any(|ep| matches!(ep, UpstreamEndpoint::Unix(_)))
        {
            return Err(WorkerDataError::InvalidConfig(
                "mTLS 1.3 is only supported for TCP upstream endpoints; unix:// endpoints cannot use TLS"
                    .into(),
            ));
        }
        self.tls = Some(TlsClientParams {
            config: tls_config,
            server_name,
        });
        Ok(self)
    }

    /// Returns the configured upstream endpoints in order.
    pub fn endpoints(&self) -> &[UpstreamEndpoint] {
        &self.endpoints
    }

    /// Returns `true` if mTLS 1.3 is enabled on this relay.
    pub fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    /// Returns the index into [`Self::endpoints`] of the last known leader endpoint.
    pub fn preferred_leader_index(&self) -> usize {
        self.preferred_idx.load(Ordering::Relaxed) % self.endpoints.len()
    }

    /// Drops all idle pooled upstream connections and advances the pool epoch so any in-flight
    /// connections established before a TLS rotation are closed upon completion rather than reused.
    pub fn evict_idle_connections(&self) {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        self.pool_epoch.fetch_add(1, Ordering::AcqRel);
        pool.clear();
    }

    #[cfg(test)]
    pub(crate) fn pool_epoch(&self) -> u64 {
        self.pool_epoch.load(Ordering::Acquire)
    }

    /// Takes an idle connection to the endpoint out of the pool, dropping the ones the upstream
    /// has closed or written to since: a request sent on one of those is lost, and for a mutation
    /// that is an unknown outcome a fresh connection avoids.
    fn take_pooled_conn(&self, endpoint_idx: usize) -> Option<(u64, UpstreamConn)> {
        loop {
            let (epoch, mut conn) = {
                let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                let epoch = self.pool_epoch.load(Ordering::Acquire);
                let pos = pool.iter().position(|p| p.endpoint_idx == endpoint_idx)?;
                (epoch, pool.swap_remove(pos).conn)
            };
            if conn.is_idle_and_open() {
                return Some((epoch, conn));
            }
        }
    }

    fn return_pooled_conn(&self, endpoint_idx: usize, conn_epoch: u64, conn: UpstreamConn) {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if conn_epoch == self.pool_epoch.load(Ordering::Acquire)
            && pool.len() < MAX_POOLED_CONNECTIONS
        {
            pool.push(PooledConn { endpoint_idx, conn });
        }
    }

    fn evict_pooled_conns(&self, endpoint_idx: usize) {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.retain(|p| p.endpoint_idx != endpoint_idx);
    }

    fn mark_avoid(&self, endpoint_idx: usize) {
        self.evict_pooled_conns(endpoint_idx);
        let mut avoid = self.avoid_until.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = avoid.get_mut(endpoint_idx) {
            *slot = Some(Instant::now() + ENDPOINT_AVOID_DURATION);
        }
    }

    fn is_avoided(&self, endpoint_idx: usize, now: Instant) -> bool {
        let avoid = self.avoid_until.lock().unwrap_or_else(|e| e.into_inner());
        avoid
            .get(endpoint_idx)
            .and_then(|t| *t)
            .is_some_and(|until| now < until)
    }

    /// SSRF guard: returns the index in `self.endpoints` matching `leader_hint`, or `None` if
    /// `leader_hint` is empty or does not match any pre-configured endpoint.
    fn match_configured_endpoint(&self, leader_hint: &str) -> Option<usize> {
        let trimmed = leader_hint.trim();
        if trimmed.is_empty() {
            return None;
        }
        let normalized = trimmed.strip_prefix("tcp://").unwrap_or(trimmed);
        let hint_sock: Option<SocketAddr> = normalized.parse().ok();

        for (idx, ep) in self.endpoints.iter().enumerate() {
            if let UpstreamEndpoint::Tcp(configured) = ep {
                if configured == normalized {
                    return Some(idx);
                }
                if let Some(target_sa) = hint_sock
                    && let Ok(cfg_sa) = configured.parse::<SocketAddr>()
                    && cfg_sa == target_sa
                {
                    return Some(idx);
                }
            }
        }
        None
    }

    fn next_round_robin_idx(&self, current: usize, now: Instant) -> usize {
        let n = self.endpoints.len();
        if n <= 1 {
            return 0;
        }
        for offset in 1..n {
            let cand = (current + offset) % n;
            if !self.is_avoided(cand, now) {
                return cand;
            }
        }
        (current + 1) % n
    }

    fn connect_endpoint(
        &self,
        endpoint_idx: usize,
    ) -> Result<(u64, UpstreamConn), WorkerDataError> {
        let epoch = self.pool_epoch.load(Ordering::Acquire);
        let conn = match &self.endpoints[endpoint_idx] {
            UpstreamEndpoint::Unix(path) => {
                if self.tls.is_some() {
                    return Err(WorkerDataError::InvalidConfig(
                        "mTLS 1.3 cannot be used with unix:// upstream endpoints".into(),
                    ));
                }
                let stream = UnixStream::connect(path).map_err(|e| {
                    WorkerDataError::UpstreamUnavailable(format!(
                        "connect unix://{} failed: {e}",
                        path.display()
                    ))
                })?;
                let conn = UpstreamConn::Unix(stream);
                conn.set_io_timeout(self.io_timeout)?;
                conn
            }
            UpstreamEndpoint::Tcp(addr) => {
                let tcp = connect_tcp_with_timeout(addr, self.handshake_timeout)?;
                let _ = tcp.set_nodelay(true);
                let conn = if let Some(ref tls) = self.tls {
                    let tls_stream = complete_client_handshake(
                        Arc::clone(&tls.config),
                        tls.server_name.clone(),
                        tcp,
                        self.handshake_timeout,
                    )?;
                    UpstreamConn::TlsTcp(Box::new(tls_stream))
                } else {
                    UpstreamConn::PlainTcp(tcp)
                };
                conn.set_io_timeout(self.io_timeout)?;
                conn
            }
        };
        Ok((epoch, conn))
    }
}

impl UpstreamDataRelay for SocketDataUpstreamRelay {
    fn forward(
        &self,
        _job_id: JobId,
        _object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError> {
        let opcode = validate_rvdt_request_frame(payload)?;
        let is_idempotent = is_idempotent_read_opcode(opcode);

        let n = self.endpoints.len();
        let deadline = Instant::now() + self.failover_timeout;
        let mut current_idx = self.preferred_leader_index();
        let mut hops = 0usize;
        let mut backoff = Duration::from_millis(25);
        let mut visited_in_round = 0usize;
        let last_err: WorkerDataError;

        loop {
            // Borrow a pooled connection or establish a fresh one.
            let (conn_epoch, mut conn) = match self.take_pooled_conn(current_idx) {
                Some(pair) => pair,
                None => match self.connect_endpoint(current_idx) {
                    Ok(pair) => pair,
                    Err(err) => {
                        // Case A: connect / TLS handshake failed BEFORE writing any request bytes.
                        // Safe to advance to another configured endpoint even for non-idempotent opcodes.
                        self.mark_avoid(current_idx);
                        visited_in_round += 1;
                        if hops >= self.max_redirect_hops || n == 1 || Instant::now() >= deadline {
                            last_err = err;
                            break;
                        }
                        hops += 1;
                        current_idx = self.next_round_robin_idx(current_idx, Instant::now());
                        if visited_in_round >= n {
                            visited_in_round = 0;
                            sleep_bounded(backoff, deadline);
                            backoff = (backoff * 2).min(Duration::from_millis(150));
                        }
                        continue;
                    }
                },
            };

            // Write the request frame and read the response frame. Until the whole frame has
            // been written the upstream cannot have run the request.
            let mut sent = false;
            let io_res = (|| -> Result<Vec<u8>, FrameExchangeError> {
                submit_request(conn.writer(), payload, &mut sent)
                    .map_err(FrameExchangeError::Io)?;
                let reply = read_rvdt_response_frame(&mut conn)?;
                check_reply_answers(payload, &reply)?;
                Ok(reply)
            })();

            match io_res {
                Ok(reply) => {
                    let status = u16::from_le_bytes([reply[10], reply[11]]);
                    if status == RVDT_STATUS_NOT_LEADER {
                        // Case B1: clean NotLeader rejection (request guaranteed NOT applied).
                        self.return_pooled_conn(current_idx, conn_epoch, conn);
                        let hint =
                            decode_strs::<2>(&reply[RVDT_HEADER_LEN..]).map(|[hint, _]| hint);
                        if hops >= self.max_redirect_hops || Instant::now() >= deadline {
                            // Exhausted redirect budget: return the NotLeader reply frame directly.
                            return Ok(reply);
                        }
                        hops += 1;
                        visited_in_round += 1;

                        let now = Instant::now();
                        let next_idx = if let Some(hint_str) = hint
                            && let Some(target_idx) = self.match_configured_endpoint(hint_str)
                            && target_idx != current_idx
                            && !self.is_avoided(target_idx, now)
                        {
                            visited_in_round = 0;
                            target_idx
                        } else {
                            let rr = self.next_round_robin_idx(current_idx, now);
                            if visited_in_round >= n || hint.is_none_or(str::is_empty) {
                                if visited_in_round >= n {
                                    visited_in_round = 0;
                                }
                                sleep_bounded(backoff, deadline);
                                backoff = (backoff * 2).min(Duration::from_millis(150));
                            }
                            rr
                        };
                        current_idx = next_idx;
                        continue;
                    }

                    if status == RVDT_STATUS_DRAINING {
                        // Case B2: clean Draining rejection (request guaranteed NOT applied).
                        // Drop this connection because the server is shutting down.
                        drop(conn);
                        self.mark_avoid(current_idx);
                        if hops >= self.max_redirect_hops || n == 1 || Instant::now() >= deadline {
                            return Ok(reply);
                        }
                        hops += 1;
                        visited_in_round += 1;
                        current_idx = self.next_round_robin_idx(current_idx, Instant::now());
                        if visited_in_round >= n {
                            visited_in_round = 0;
                            sleep_bounded(backoff, deadline);
                            backoff = (backoff * 2).min(Duration::from_millis(150));
                        }
                        continue;
                    }

                    // Normal reply (Ok or application-level status): keep connection pooled and
                    // remember this endpoint as the preferred leader.
                    self.return_pooled_conn(current_idx, conn_epoch, conn);
                    self.preferred_idx.store(current_idx, Ordering::Relaxed);
                    return Ok(reply);
                }
                Err(FrameExchangeError::Protocol(msg)) => {
                    drop(conn);
                    if !is_pure_read_opcode(opcode) {
                        return Err(WorkerDataError::UpstreamOutcomeUnknown(format!(
                            "upstream {} answered opcode 0x{opcode:04x} with a frame that cannot be used: {msg}",
                            self.endpoints[current_idx]
                        )));
                    }
                    return Err(WorkerDataError::Protocol(msg));
                }
                Err(FrameExchangeError::Io(io_err)) => {
                    // Case C: I/O error AFTER write_all was attempted. Drop the broken connection,
                    // evict any other stale pooled connections to this endpoint, and avoid it.
                    drop(conn);
                    self.mark_avoid(current_idx);
                    if !is_idempotent {
                        if n > 1 {
                            let next = self.next_round_robin_idx(current_idx, Instant::now());
                            self.preferred_idx.store(next, Ordering::Relaxed);
                        }
                        // STRICT NON-IDEMPOTENT SAFETY: never retry a mutating or unknown opcode
                        // after request bytes were written to the socket!
                        let endpoint = &self.endpoints[current_idx];
                        return Err(if sent {
                            WorkerDataError::UpstreamOutcomeUnknown(format!(
                                "upstream {endpoint} failed after non-idempotent opcode 0x{opcode:04x} was sent: {io_err}"
                            ))
                        } else {
                            WorkerDataError::UpstreamUnavailable(format!(
                                "upstream {endpoint} failed before non-idempotent opcode 0x{opcode:04x} was written: {io_err}"
                            ))
                        });
                    }

                    visited_in_round += 1;
                    if hops >= self.max_redirect_hops || n == 1 || Instant::now() >= deadline {
                        last_err = WorkerDataError::UpstreamUnavailable(format!(
                            "upstream {} I/O error on idempotent opcode 0x{opcode:04x}: {io_err}",
                            self.endpoints[current_idx]
                        ));
                        break;
                    }
                    hops += 1;
                    current_idx = self.next_round_robin_idx(current_idx, Instant::now());
                    if visited_in_round >= n {
                        visited_in_round = 0;
                        sleep_bounded(backoff, deadline);
                        backoff = (backoff * 2).min(Duration::from_millis(150));
                    }
                }
            }
        }

        Err(last_err)
    }
}

fn submit_request(writer: &mut dyn Write, payload: &[u8], sent: &mut bool) -> io::Result<()> {
    // The server does not dispatch an incomplete frame.
    writer.write_all(payload)?;
    *sent = true;
    writer.flush()
}

#[derive(Debug)]
enum FrameExchangeError {
    Io(io::Error),
    Protocol(String),
}

fn validate_rvdt_request_frame(payload: &[u8]) -> Result<u16, WorkerDataError> {
    if payload.len() < RVDT_HEADER_LEN {
        return Err(WorkerDataError::Protocol(format!(
            "RVDT request frame too short: {} bytes (minimum {RVDT_HEADER_LEN})",
            payload.len()
        )));
    }
    if payload[0..4] != RVDT_MAGIC {
        return Err(WorkerDataError::Protocol(format!(
            "invalid RVDT request magic: {:?}",
            &payload[0..4]
        )));
    }
    let version = u16::from_le_bytes([payload[4], payload[5]]);
    if version != RVDT_VERSION {
        return Err(WorkerDataError::Protocol(format!(
            "unsupported RVDT request version {version} (expected {RVDT_VERSION})"
        )));
    }
    let flags = u16::from_le_bytes([payload[6], payload[7]]);
    if (flags & !RVDT_KNOWN_FLAGS) != 0 {
        return Err(WorkerDataError::Protocol(format!(
            "unknown RVDT request flags 0x{:04x}",
            flags & !RVDT_KNOWN_FLAGS
        )));
    }
    if (flags & RVDT_FLAG_RESPONSE) != 0 {
        return Err(WorkerDataError::Protocol(
            "RVDT request frame must not set FLAG_RESPONSE".into(),
        ));
    }
    if (flags & RVDT_FLAG_GRANT) != 0 {
        return Err(WorkerDataError::Protocol(
            "RVDT request frame must not set FLAG_GRANT".into(),
        ));
    }
    let opcode = u16::from_le_bytes([payload[8], payload[9]]);
    if opcode == RVDT_OPCODE_GRANT_PRESENT {
        return Err(WorkerDataError::Protocol(
            "RVDT request frame must not relay GrantPresent".into(),
        ));
    }
    let payload_len =
        u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]) as usize;
    if payload_len > MAX_RVDT_FRAME_LEN {
        return Err(WorkerDataError::MessageTooLarge {
            len: payload_len,
            max: MAX_RVDT_FRAME_LEN,
        });
    }
    if RVDT_HEADER_LEN + payload_len != payload.len() {
        return Err(WorkerDataError::Protocol(format!(
            "RVDT request frame length mismatch: header declares {} payload bytes, frame has {} total bytes",
            payload_len,
            payload.len()
        )));
    }
    Ok(opcode)
}

fn read_rvdt_response_frame(conn: &mut UpstreamConn) -> Result<Vec<u8>, FrameExchangeError> {
    let mut header = [0u8; RVDT_HEADER_LEN];
    conn.read_exact_bytes(&mut header)
        .map_err(FrameExchangeError::Io)?;

    if header[0..4] != RVDT_MAGIC {
        return Err(FrameExchangeError::Protocol(format!(
            "invalid RVDT response magic: {:?}",
            &header[0..4]
        )));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != RVDT_VERSION {
        return Err(FrameExchangeError::Protocol(format!(
            "unsupported RVDT response version {version} (expected {RVDT_VERSION})"
        )));
    }
    let flags = u16::from_le_bytes([header[6], header[7]]);
    if (flags & RVDT_FLAG_RESPONSE) == 0 {
        return Err(FrameExchangeError::Protocol(
            "RVDT response frame missing FLAG_RESPONSE".into(),
        ));
    }
    let status = u16::from_le_bytes([header[10], header[11]]);
    if flags & !RVDT_KNOWN_FLAGS != 0
        || flags & RVDT_FLAG_STREAM_END == 0
        || status > RVDT_STATUS_FENCING_TOKEN_STALE
    {
        return Err(FrameExchangeError::Protocol(format!(
            "invalid unary RVDT response flags {flags:#06x} or status {status}"
        )));
    }
    let payload_len = u32::from_le_bytes([header[20], header[21], header[22], header[23]]) as usize;
    if payload_len > MAX_RVDT_FRAME_LEN {
        return Err(FrameExchangeError::Protocol(format!(
            "RVDT response payload_len {payload_len} exceeds maximum {MAX_RVDT_FRAME_LEN}"
        )));
    }

    let mut frame = vec![0u8; RVDT_HEADER_LEN + payload_len];
    frame[..RVDT_HEADER_LEN].copy_from_slice(&header);
    if payload_len > 0 {
        conn.read_exact_bytes(&mut frame[RVDT_HEADER_LEN..])
            .map_err(FrameExchangeError::Io)?;
    }
    Ok(frame)
}

/// A reply answers a request when it carries the request's opcode and stream id. The one frame a
/// server sends unasked is the drain notice (`Draining`, opcode `Ping`, stream id `0`): every
/// request it executed on the connection was answered before it, so the outstanding one did not
/// run. Any other frame says nothing about the request, a refusal included, and neither does a
/// `NotLeader` or `Draining` whose body is not the one the protocol gives it.
fn check_reply_answers(request: &[u8], reply: &[u8]) -> Result<(), FrameExchangeError> {
    let opcode = u16::from_le_bytes([reply[8], reply[9]]);
    let status = u16::from_le_bytes([reply[10], reply[11]]);
    let stream_id = u64::from_le_bytes(reply[12..20].try_into().expect("8 bytes"));
    let notice = status == RVDT_STATUS_DRAINING && opcode == RVDT_OPCODE_PING && stream_id == 0;
    if !notice && (reply[8..10] != request[8..10] || reply[12..20] != request[12..20]) {
        return Err(FrameExchangeError::Protocol(format!(
            "RVDT response for opcode 0x{opcode:04x} stream {stream_id} (status {status}) does not answer the request"
        )));
    }
    let body = &reply[RVDT_HEADER_LEN..];
    let whole = match status {
        RVDT_STATUS_NOT_LEADER => decode_strs::<2>(body).is_some(),
        RVDT_STATUS_DRAINING => decode_strs::<1>(body).is_some(),
        _ => true,
    };
    if !whole {
        return Err(FrameExchangeError::Protocol(format!(
            "RVDT refusal with status {status} has a malformed body"
        )));
    }
    Ok(())
}

/// Decodes `N` strings (`len: u32` LE + UTF-8 bytes each) that fill `payload` exactly.
fn decode_strs<const N: usize>(payload: &[u8]) -> Option<[&str; N]> {
    let mut rest = payload;
    let mut strs = [""; N];
    for s in &mut strs {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let (bytes, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        *s = std::str::from_utf8(bytes).ok()?;
        rest = tail;
    }
    rest.is_empty().then_some(strs)
}

fn sleep_bounded(dur: Duration, deadline: Instant) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let to_sleep = dur.min(remaining);
    if !to_sleep.is_zero() {
        thread::sleep(to_sleep);
    }
}

fn connect_tcp_with_timeout(addr: &str, timeout: Duration) -> Result<TcpStream, WorkerDataError> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| {
            WorkerDataError::UpstreamUnavailable(format!("resolve upstream {addr:?} failed: {e}"))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(WorkerDataError::UpstreamUnavailable(format!(
            "resolve upstream {addr:?} returned no addresses"
        )));
    }
    let mut last_err = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(WorkerDataError::UpstreamUnavailable(format!(
        "connect tcp://{addr} failed: {}",
        last_err.expect("at least one resolved address")
    )))
}

fn flush_client_alerts(conn: &mut ClientConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

fn complete_client_handshake(
    tls_config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    mut stream: TcpStream,
    timeout: Duration,
) -> Result<StreamOwned<ClientConnection, TcpStream>, WorkerDataError> {
    let mut conn = ClientConnection::new(tls_config, server_name).map_err(|e| {
        WorkerDataError::UpstreamUnavailable(format!("TLS client connection init failed: {e}"))
    })?;
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            flush_client_alerts(&mut conn, &mut stream);
            return Err(WorkerDataError::UpstreamUnavailable(
                "TLS 1.3 client handshake timed out".into(),
            ));
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(remaining));
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(WorkerDataError::UpstreamUnavailable(
                    "TLS 1.3 client handshake EOF".into(),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_client_alerts(&mut conn, &mut stream);
                return Err(WorkerDataError::UpstreamUnavailable(format!(
                    "TLS 1.3 client handshake failed: {e}"
                )));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn flush_failure_after_complete_submission_keeps_the_request_sent() {
        struct LateFailure(Vec<u8>);
        impl Write for LateFailure {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("late flush failure"))
            }
        }
        let mut writer = LateFailure(Vec::new());
        let mut sent = false;
        assert!(submit_request(&mut writer, b"whole frame", &mut sent).is_err());
        assert_eq!(writer.0, b"whole frame");
        assert!(sent, "a failed flush follows complete submission");
        let mut too_small = [0u8; 3];
        let mut sent = false;
        assert!(submit_request(&mut too_small.as_mut_slice(), b"whole frame", &mut sent).is_err());
        assert!(!sent);
    }

    #[test]
    fn ring_fetch_is_not_classified_as_idempotent_read() {
        assert!(!is_idempotent_read_opcode(0x0102)); // RingFetch advances reader cursor
        assert!(!is_idempotent_read_opcode(0x0101)); // RingAppend
        assert!(!is_idempotent_read_opcode(0x0201)); // QueuePut
        assert!(!is_idempotent_read_opcode(0x0202)); // QueueGet
        assert!(!is_idempotent_read_opcode(0x0401)); // CounterAdd
        assert!(!is_idempotent_read_opcode(0x0501)); // LockAcquire
        assert!(is_idempotent_read_opcode(0x0002)); // Ping
        assert!(is_idempotent_read_opcode(0x0301)); // DictGet
        assert!(is_idempotent_read_opcode(0x0402)); // CounterGet
    }

    #[test]
    fn mark_avoid_evicts_stale_pooled_connections_for_failed_endpoint_only() {
        let l0 = TcpListener::bind("127.0.0.1:0").unwrap();
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let a0 = l0.local_addr().unwrap();
        let a1 = l1.local_addr().unwrap();

        let relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(a0.to_string()),
            UpstreamEndpoint::Tcp(a1.to_string()),
        ])
        .unwrap();

        for _ in 0..3 {
            let c0 = TcpStream::connect(a0).unwrap();
            let _ = l0.accept().unwrap();
            relay.return_pooled_conn(0, 0, UpstreamConn::PlainTcp(c0));
        }
        let c1 = TcpStream::connect(a1).unwrap();
        let _peer1 = l1.accept().unwrap();
        relay.return_pooled_conn(1, 0, UpstreamConn::PlainTcp(c1));

        assert_eq!(relay.pool.lock().unwrap().len(), 4);
        relay.mark_avoid(0);
        {
            let pool = relay.pool.lock().unwrap();
            assert_eq!(pool.len(), 1);
            assert_eq!(pool[0].endpoint_idx, 1);
        }

        let (epoch, in_flight) = relay.take_pooled_conn(1).unwrap();
        relay.evict_idle_connections();
        relay.return_pooled_conn(1, epoch, in_flight);
        assert_eq!(relay.pool.lock().unwrap().len(), 0);
    }

    #[test]
    fn read_rvdt_response_frame_rejects_missing_response_flag() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut hdr = [0u8; RVDT_HEADER_LEN];
            hdr[0..4].copy_from_slice(&RVDT_MAGIC);
            hdr[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
            // flags = 0 (missing RVDT_FLAG_RESPONSE)
            hdr[6..8].copy_from_slice(&0u16.to_le_bytes());
            hdr[8..10].copy_from_slice(&0x0002u16.to_le_bytes());
            s.write_all(&hdr).unwrap();
        });

        let stream = TcpStream::connect(addr).unwrap();
        let mut conn = UpstreamConn::PlainTcp(stream);
        let err = read_rvdt_response_frame(&mut conn).unwrap_err();
        assert!(
            matches!(err, FrameExchangeError::Protocol(ref msg) if msg.contains("FLAG_RESPONSE"))
        );
        srv.join().unwrap();
    }

    #[test]
    fn read_rvdt_response_frame_accepts_flag_grant_and_rejects_unknown_flags() {
        assert_eq!(RVDT_KNOWN_FLAGS, 0x003f);

        let send_and_read = |flags: u16| -> Result<Vec<u8>, FrameExchangeError> {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut hdr = [0u8; RVDT_HEADER_LEN];
                hdr[0..4].copy_from_slice(&RVDT_MAGIC);
                hdr[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
                hdr[6..8].copy_from_slice(&flags.to_le_bytes());
                hdr[8..10].copy_from_slice(&RVDT_OPCODE_PING.to_le_bytes());
                hdr[12..20].copy_from_slice(&7u64.to_le_bytes());
                s.write_all(&hdr).unwrap();
            });
            let stream = TcpStream::connect(addr).unwrap();
            let mut conn = UpstreamConn::PlainTcp(stream);
            let res = read_rvdt_response_frame(&mut conn);
            srv.join().unwrap();
            res
        };

        let ok = send_and_read(RVDT_FLAG_RESPONSE | RVDT_FLAG_STREAM_END | RVDT_FLAG_GRANT)
            .expect("FLAG_GRANT must be accepted");
        assert_eq!(ok.len(), RVDT_HEADER_LEN);

        for unknown_bit in [0x0040u16, 0x8000u16] {
            let err = send_and_read(RVDT_FLAG_RESPONSE | RVDT_FLAG_STREAM_END | unknown_bit)
                .expect_err("unknown flag bit must be rejected");
            assert!(
                matches!(err, FrameExchangeError::Protocol(ref msg) if msg.contains("invalid unary RVDT response flags")),
                "unexpected error for bit {unknown_bit:#06x}: {err:?}"
            );
        }
    }

    #[test]
    fn validate_rvdt_request_frame_rejects_flag_grant_unknown_flags_and_grant_present() {
        let make_req = |flags: u16, opcode: u16| -> [u8; RVDT_HEADER_LEN] {
            let mut hdr = [0u8; RVDT_HEADER_LEN];
            hdr[0..4].copy_from_slice(&RVDT_MAGIC);
            hdr[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
            hdr[6..8].copy_from_slice(&flags.to_le_bytes());
            hdr[8..10].copy_from_slice(&opcode.to_le_bytes());
            hdr[12..20].copy_from_slice(&1u64.to_le_bytes());
            hdr
        };

        assert_eq!(
            validate_rvdt_request_frame(&make_req(0, RVDT_OPCODE_PING)).unwrap(),
            RVDT_OPCODE_PING
        );
        for bad_flags in [RVDT_FLAG_GRANT, 0x0040u16, 0x8000u16] {
            assert!(
                matches!(
                    validate_rvdt_request_frame(&make_req(bad_flags, RVDT_OPCODE_PING)),
                    Err(WorkerDataError::Protocol(_))
                ),
                "request flags {bad_flags:#06x} must be rejected"
            );
        }
        assert!(matches!(
            validate_rvdt_request_frame(&make_req(0, RVDT_OPCODE_GRANT_PRESENT)),
            Err(WorkerDataError::Protocol(_))
        ));
    }
}
