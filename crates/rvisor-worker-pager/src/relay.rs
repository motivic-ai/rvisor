//! Worker-authenticated shared-volume call relay.
//!
//! Volume RPC calls from a sandbox travel over the sandbox's pager ring instead of the guest
//! network stack (so deny-all egress policies never sever volume access). The pager verifies
//! `volume_id` against the sandbox's worker-registered `volume_allowlist`, validates every
//! outbound `RVVM` request frame against the authoritative `(job_id, tenant_id, placement_epoch,
//! volume_id, seq)` identity and per-sandbox `session_id` ownership table, and forwards only
//! authorized frames to `rvisor-infra-volume`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_common::bin::BinReader;
use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};

use crate::error::PagerError;
use crate::external::SandboxRegistration;
use crate::proto::MAX_VOLUME_RELAY_PAYLOAD;

use rvisor_protocol::wire::rvvm::{
    MIN_VOLUME_PROTO_VERSION, MSG_HELLO, MSG_REQUEST, MSG_RESPONSE, REQ_ANNOUNCE_PAUSE,
    REQ_CHECK_WRITABLE_SHARED_MMAP, REQ_GET_EXTENTS, REQ_LOOKUP, REQ_OPEN_SESSION,
    REQ_POLL_RECALLS, REQ_REPORT_RECALL_PROGRESS, REQ_SYMLINK, RESP_SESSION_OPENED,
    VOLUME_FRAME_HEADER_LEN, VOLUME_FRAME_MAGIC, VOLUME_PROTO_VERSION as MAX_VOLUME_PROTO_VERSION,
    WIRE_CODE_NOT_LEADER,
};

/// Byte offset of the 8-byte `tenant_id` field inside an `RVVM` `OpenSession` /
/// `OpenSnapshotSession` request frame:
/// 20-byte header + 18-byte request envelope (`session_id(8) + seq(8) + tag(2)`) + 8-byte `volume_id`.
const OPEN_SESSION_TENANT_OFFSET: usize = VOLUME_FRAME_HEADER_LEN + 18 + 8;

/// `RVVM` request tags added by Wave 3A D12 (`SnapshotVolume`, `OpenSnapshotSession`, `WaitRecalls`, `QueryLock`).
const REQ_SNAPSHOT_VOLUME: u16 = 23;
const REQ_OPEN_SNAPSHOT_SESSION: u16 = 33;
const REQ_WAIT_RECALLS: u16 = 34;
const REQ_QUERY_LOCK: u16 = 35;

/// Maximum full passes across configured volume cluster endpoints during Raft failover / election.
const MAX_FAILOVER_ROUNDS: usize = 4;

/// Base backoff between full cluster retry rounds when all endpoints report `NotLeader`.
const FAILOVER_ROUND_BACKOFF_MS: u64 = 25;

/// Maximum idle connections retained in the relay connection pool.
const MAX_POOLED_CONNS: usize = 16;

const RELAY_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Pluggable backend forwarding authenticated shared-volume RPC payloads to `rvisor-infra-volume`.
pub trait VolumeRelayBackend: Send + Sync {
    /// Forward one volume RPC payload stamped with worker-authenticated sandbox identity.
    fn forward(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        epoch: PlacementEpoch,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError>;

    /// Revoke any cached volume session bindings owned by `job_id` when the sandbox unregisters.
    fn revoke_sandbox(&self, _job_id: JobId) {}
}

/// Authorizing wrapper around a [`VolumeRelayBackend`].
pub struct VolumeRelay {
    backend: Arc<dyn VolumeRelayBackend>,
}

impl fmt::Debug for VolumeRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolumeRelay").finish_non_exhaustive()
    }
}

impl VolumeRelay {
    /// Construct a [`VolumeRelay`] delegating authorized calls to `backend`.
    pub fn new(backend: Arc<dyn VolumeRelayBackend>) -> Self {
        Self { backend }
    }

    /// Verify `volume_id` is in `reg.volume_allowlist`, stamp authoritative `(job_id, tenant_id,
    /// placement_epoch)`, and forward `payload`.
    pub fn forward_authorized(
        &self,
        reg: &SandboxRegistration,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        if !reg.is_volume_allowed(volume_id) {
            return Err(PagerError::Unauthorized(format!(
                "sandbox {:?} (tenant {}) is not allowed to access volume {volume_id}",
                reg.job_id, reg.tenant_id
            )));
        }
        self.backend.forward(
            reg.job_id,
            reg.tenant_id,
            reg.placement_epoch,
            volume_id,
            seq,
            payload,
        )
    }

    /// Notify the backend that `job_id` has been unregistered so any session bindings are dropped.
    pub fn revoke_sandbox(&self, job_id: JobId) {
        self.backend.revoke_sandbox(job_id);
    }
}

/// Target endpoint for [`SocketVolumeRelayBackend`] pointing at a running `rvisor-infra-volume`
/// daemon over TCP or Unix domain sockets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeRelayEndpoint {
    Tcp(String),
    Unix(PathBuf),
}

impl VolumeRelayEndpoint {
    /// Parse a `--volume-addr` endpoint (`unix:///path`, `unix:/path`, `/path`, `./path`, or
    /// TCP `host:port`), matching `rvisor-infra-volume::ListenEndpoint::parse`.
    pub fn parse(spec: &str) -> Result<Self, PagerError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(PagerError::InvalidConfig(
                "--volume-addr endpoint cannot be empty".into(),
            ));
        }
        if let Some(path) = trimmed.strip_prefix("unix://") {
            if path.is_empty() {
                return Err(PagerError::InvalidConfig(
                    "--volume-addr unix:// endpoint requires a non-empty socket path".into(),
                ));
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if let Some(path) = trimmed.strip_prefix("unix:") {
            if path.is_empty() {
                return Err(PagerError::InvalidConfig(
                    "--volume-addr unix: endpoint requires a non-empty socket path".into(),
                ));
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if trimmed.starts_with('/') || trimmed.starts_with("./") {
            return Ok(Self::Unix(PathBuf::from(trimmed)));
        }
        Ok(Self::Tcp(trimmed.to_owned()))
    }
}

#[derive(Clone)]
struct RelayTlsConfig {
    server_name: ServerName<'static>,
    client_config: Arc<ClientConfig>,
}

impl fmt::Debug for RelayTlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayTlsConfig")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

enum RelayStream {
    Tcp(TcpStream),
    TcpTls(Box<StreamOwned<ClientConnection, TcpStream>>),
    Unix(UnixStream),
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
                ErrorKind::TimedOut,
                "TLS handshake with volume endpoint timed out",
            ));
        }
        let _ = stream.set_read_timeout(Some(rem));
        let _ = stream.set_write_timeout(Some(rem));
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF during TLS handshake with volume endpoint",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("TLS handshake with volume endpoint timed out: {e}"),
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl RelayStream {
    fn connect(
        endpoint: &VolumeRelayEndpoint,
        timeout: Duration,
        tls: Option<&RelayTlsConfig>,
    ) -> io::Result<Self> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "volume relay connect deadline exceeded",
            ));
        }
        match endpoint {
            VolumeRelayEndpoint::Tcp(addr) => {
                let deadline = Instant::now() + timeout;
                let mut last_err = None;
                let mut addrs = addr.to_socket_addrs()?;
                let mut stream = loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(last_err.unwrap_or_else(|| {
                            io::Error::new(
                                ErrorKind::TimedOut,
                                format!("timed out connecting to volume endpoint {addr:?}"),
                            )
                        }));
                    }
                    match addrs.next() {
                        Some(sa) => match TcpStream::connect_timeout(&sa, remaining) {
                            Ok(s) => break s,
                            Err(e) => last_err = Some(e),
                        },
                        None => {
                            return Err(last_err.unwrap_or_else(|| {
                                io::Error::new(
                                    ErrorKind::AddrNotAvailable,
                                    format!("failed to resolve volume endpoint {addr:?}"),
                                )
                            }));
                        }
                    }
                };
                let _ = stream.set_nodelay(true);
                let io_rem = deadline.saturating_duration_since(Instant::now());
                if io_rem.is_zero() {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        format!("timed out before TLS handshake with volume endpoint {addr:?}"),
                    ));
                }
                let _ = stream.set_read_timeout(Some(io_rem));
                let _ = stream.set_write_timeout(Some(io_rem));
                match tls {
                    Some(tls_cfg) => {
                        let mut conn = ClientConnection::new(
                            Arc::clone(&tls_cfg.client_config),
                            tls_cfg.server_name.clone(),
                        )
                        .map_err(io::Error::other)?;
                        complete_client_handshake(&mut conn, &mut stream, deadline)?;
                        Ok(Self::TcpTls(Box::new(StreamOwned::new(conn, stream))))
                    }
                    None => Ok(Self::Tcp(stream)),
                }
            }
            VolumeRelayEndpoint::Unix(path) => {
                if tls.is_some() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "TLS is only supported for TCP volume endpoints, not Unix domain sockets",
                    ));
                }
                let s = UnixStream::connect(path)?;
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
                Ok(Self::Unix(s))
            }
        }
    }

    fn set_timeouts(&self, timeout: Duration) {
        let dur = Some(timeout);
        match self {
            Self::Tcp(s) => {
                let _ = s.set_read_timeout(dur);
                let _ = s.set_write_timeout(dur);
            }
            Self::TcpTls(s) => {
                let _ = s.get_ref().set_read_timeout(dur);
                let _ = s.get_ref().set_write_timeout(dur);
            }
            Self::Unix(s) => {
                let _ = s.set_read_timeout(dur);
                let _ = s.set_write_timeout(dur);
            }
        }
    }
}

impl Read for RelayStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::TcpTls(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for RelayStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::TcpTls(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::TcpTls(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum InspectedFrame {
    Hello,
    OpenSession,
    AnnouncePause,
    PollRecalls,
    SessionOp { seq: u64 },
}

impl InspectedFrame {
    /// Whether this frame can be safely resent on a fresh connection if a previously pooled
    /// socket fails during a round-trip (`Hello`, `AnnouncePause`, or a deduplicated
    /// `SessionOp` with `seq > 0`).
    const fn is_idempotent_retryable(self) -> bool {
        match self {
            Self::Hello | Self::AnnouncePause => true,
            Self::SessionOp { seq } => seq > 0,
            Self::OpenSession | Self::PollRecalls => false,
        }
    }
}

#[derive(Default)]
struct SessionOwnership {
    /// Active `session_id -> (job_id, volume_id)` mappings granted via authorized `OpenSession`.
    by_session: HashMap<u64, (JobId, u64)>,
    /// Reverse index `(job_id, volume_id) -> active session_id` so superseded sessions are evicted.
    by_owner: HashMap<(JobId, u64), u64>,
    /// Tokens for currently in-flight `OpenSession` RPCs, cleared by `revoke_job` so a racing
    /// `unregister_sandbox` never leaves a stale session entry behind when the reply arrives.
    next_open_token: u64,
    in_flight_opens: HashSet<(JobId, u64)>,
}

impl SessionOwnership {
    fn begin_open(&mut self, job_id: JobId) -> u64 {
        let token = self.next_open_token;
        self.next_open_token = self.next_open_token.wrapping_add(1);
        self.in_flight_opens.insert((job_id, token));
        token
    }

    fn finish_open(&mut self, token: u64, job_id: JobId, volume_id: u64, session_id: Option<u64>) {
        if self.in_flight_opens.remove(&(job_id, token))
            && let Some(sid) = session_id
            && sid != 0
        {
            if let Some(&cur_sid) = self.by_owner.get(&(job_id, volume_id))
                && cur_sid >= sid
            {
                return;
            }
            if let Some(old_sid) = self.by_owner.insert((job_id, volume_id), sid) {
                self.by_session.remove(&old_sid);
            }
            self.by_session.insert(sid, (job_id, volume_id));
        }
    }

    fn is_owned_by(&self, session_id: u64, job_id: JobId, volume_id: u64) -> bool {
        self.by_session.get(&session_id) == Some(&(job_id, volume_id))
    }

    fn revoke_job(&mut self, job_id: JobId) {
        self.by_owner.retain(|&(j, _), _| j != job_id);
        self.by_session.retain(|_, &mut (j, _)| j != job_id);
        self.in_flight_opens.retain(|&(j, _)| j != job_id);
    }
}

enum RoundTripError {
    /// Failed while writing/flushing the request (broken/closed idle socket before reply).
    WriteIo(io::Error),
    /// Timed out waiting for reply (server may still be executing; never auto-retry).
    TimedOut(io::Error),
    /// Socket read error / unexpected EOF while reading reply.
    ReadIo(io::Error),
    /// Wire framing or protocol violation (never auto-retry).
    Protocol(PagerError),
}

impl From<RoundTripError> for PagerError {
    fn from(err: RoundTripError) -> Self {
        match err {
            RoundTripError::WriteIo(e)
            | RoundTripError::TimedOut(e)
            | RoundTripError::ReadIo(e) => PagerError::Io(e),
            RoundTripError::Protocol(p) => p,
        }
    }
}

/// [`VolumeRelayBackend`] that authorizes and forwards `RVVM`-framed volume RPC payloads directly
/// to a single `rvisor-infra-volume` server or a multi-node Raft cluster over TCP, TLS 1.3 mTLS,
/// or Unix domain sockets.
///
/// Enforces tenant/job/volume/epoch isolation on every outbound frame:
/// - Rejects admin-only `VolumeRequest` discriminants (`CreateVolume`, `GetVolumeInfo`,
///   `SnapshotVolume`, `CompactInode`, `ImportBucketPrefix`, `ExportBucketPrefix`, `QueryGcRoots`).
/// - Enforces authoritative `(job_id, volume_id, placement_epoch)` on `OpenSession`,
///   `PollRecalls`, and `AnnouncePause`.
/// - Binds every `SessionOpened.session_id` to `(job_id, volume_id)` and rejects session-scoped
///   RPCs targeting any unowned `session_id` or mismatched `seq`.
/// - Pools idle connections per endpoint without holding locks across network I/O, bounds reply
///   sizes to [`MAX_VOLUME_RELAY_PAYLOAD`], and when configured with multiple Raft endpoints,
///   follows configured `NotLeader` leader hints (ignoring unconfigured/untrusted addresses) and
///   fails over across cluster endpoints within the overall RPC timeout.
pub struct SocketVolumeRelayBackend {
    endpoints: Vec<VolumeRelayEndpoint>,
    active_idx: AtomicUsize,
    timeout: Duration,
    tls: Option<RelayTlsConfig>,
    pools: Vec<Mutex<Vec<RelayStream>>>,
    sessions: RwLock<SessionOwnership>,
}

impl fmt::Debug for SocketVolumeRelayBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocketVolumeRelayBackend")
            .field("endpoints", &self.endpoints)
            .field("active_idx", &self.active_idx.load(Ordering::Relaxed))
            .field("timeout", &self.timeout)
            .field("tls", &self.tls)
            .finish()
    }
}

impl SocketVolumeRelayBackend {
    /// Construct a relay backend targeting `endpoint` with default 10-second socket timeout.
    pub fn new(endpoint: VolumeRelayEndpoint) -> Self {
        Self::with_timeout(endpoint, RELAY_IO_TIMEOUT)
    }

    /// Construct a relay backend targeting one or more Raft volume-service endpoints with the
    /// default 10-second timeout.
    pub fn new_cluster(endpoints: Vec<VolumeRelayEndpoint>) -> Result<Self, PagerError> {
        Self::with_cluster_timeout(endpoints, RELAY_IO_TIMEOUT)
    }

    /// Parse `spec` (either a single endpoint or a comma-separated list of Raft cluster endpoints)
    /// via [`VolumeRelayEndpoint::parse`] and construct a [`SocketVolumeRelayBackend`].
    pub fn parse(spec: &str) -> Result<Self, PagerError> {
        Self::parse_list(&[spec.to_owned()])
    }

    /// Parse one or more `--volume-addr` values (each of which may itself be comma-separated)
    /// into a multi-endpoint [`SocketVolumeRelayBackend`].
    pub fn parse_list(specs: &[String]) -> Result<Self, PagerError> {
        let mut endpoints = Vec::new();
        for raw in specs {
            if raw.trim().is_empty() {
                return Err(PagerError::InvalidConfig(
                    "--volume-addr endpoint cannot be empty".into(),
                ));
            }
            for part in raw.split(',') {
                let ep = VolumeRelayEndpoint::parse(part)?;
                if !endpoints.contains(&ep) {
                    endpoints.push(ep);
                }
            }
        }
        Self::new_cluster(endpoints)
    }

    /// Construct a relay backend with an explicit socket read/write/connect timeout.
    pub fn with_timeout(endpoint: VolumeRelayEndpoint, timeout: Duration) -> Self {
        Self {
            endpoints: vec![endpoint],
            active_idx: AtomicUsize::new(0),
            timeout,
            tls: None,
            pools: vec![Mutex::new(Vec::new())],
            sessions: RwLock::new(SessionOwnership::default()),
        }
    }

    /// Construct a multi-endpoint relay backend with an explicit overall RPC timeout.
    pub fn with_cluster_timeout(
        endpoints: Vec<VolumeRelayEndpoint>,
        timeout: Duration,
    ) -> Result<Self, PagerError> {
        if endpoints.is_empty() {
            return Err(PagerError::InvalidConfig(
                "SocketVolumeRelayBackend requires at least one volume endpoint".into(),
            ));
        }
        if timeout.is_zero() {
            return Err(PagerError::InvalidConfig(
                "SocketVolumeRelayBackend timeout must be non-zero".into(),
            ));
        }
        let pools = (0..endpoints.len())
            .map(|_| Mutex::new(Vec::new()))
            .collect();
        Ok(Self {
            endpoints,
            active_idx: AtomicUsize::new(0),
            timeout,
            tls: None,
            pools,
            sessions: RwLock::new(SessionOwnership::default()),
        })
    }

    /// Enable TLS 1.3 mTLS on all outbound TCP volume relay connections.
    ///
    /// Fails closed if any configured endpoint is a Unix domain socket.
    pub fn with_tls_config(
        mut self,
        server_name: ServerName<'static>,
        client_config: Arc<ClientConfig>,
    ) -> Result<Self, PagerError> {
        if self
            .endpoints
            .iter()
            .any(|ep| matches!(ep, VolumeRelayEndpoint::Unix(_)))
        {
            return Err(PagerError::InvalidConfig(
                "TLS is only supported for TCP --volume-addr endpoints, not Unix domain sockets"
                    .into(),
            ));
        }
        self.tls = Some(RelayTlsConfig {
            server_name,
            client_config,
        });
        Ok(self)
    }

    /// Return the configured volume-service endpoints.
    pub fn endpoints(&self) -> &[VolumeRelayEndpoint] {
        &self.endpoints
    }

    /// Return whether outbound TLS 1.3 mTLS is enabled on this relay backend.
    pub fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    fn pop_pooled(&self, idx: usize) -> Option<RelayStream> {
        self.pools[idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
    }

    fn return_pooled(&self, idx: usize, stream: RelayStream) {
        let mut guard = self.pools[idx].lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_POOLED_CONNS {
            guard.push(stream);
        }
    }

    /// Match a `NotLeader` `leader_hint` string strictly against configured endpoints (never
    /// dialing an unconfigured or untrusted address advertised over the wire).
    fn resolve_configured_hint_idx(&self, hint: &str) -> Option<usize> {
        if let Some(pos) = self
            .endpoints
            .iter()
            .position(|ep| matches!(ep, VolumeRelayEndpoint::Tcp(s) if s == hint))
        {
            return Some(pos);
        }
        let hint_sa = hint.parse::<SocketAddr>().ok()?;
        self.endpoints.iter().position(|ep| {
            matches!(
                ep,
                VolumeRelayEndpoint::Tcp(s) if s.parse::<SocketAddr>().ok() == Some(hint_sa)
            )
        })
    }

    fn authorize_outbound_frame(
        &self,
        job_id: JobId,
        epoch: PlacementEpoch,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<InspectedFrame, PagerError> {
        if payload.len() < VOLUME_FRAME_HEADER_LEN {
            return Err(PagerError::InvalidRequest(format!(
                "volume relay payload too short for RVVM header: {} < {VOLUME_FRAME_HEADER_LEN}",
                payload.len()
            )));
        }
        if payload.len() > MAX_VOLUME_RELAY_PAYLOAD {
            return Err(PagerError::InvalidRequest(format!(
                "volume relay payload {} exceeds max {MAX_VOLUME_RELAY_PAYLOAD}",
                payload.len()
            )));
        }
        let mut r = BinReader::new(payload);
        let magic = r
            .get_exact::<4>()
            .map_err(|e| PagerError::InvalidRequest(format!("RVVM header truncated: {e}")))?;
        if magic != VOLUME_FRAME_MAGIC {
            return Err(PagerError::InvalidRequest(format!(
                "volume relay payload missing RVVM magic: {magic:?}"
            )));
        }
        let version = r
            .get_u16()
            .map_err(|e| PagerError::InvalidRequest(format!("RVVM header truncated: {e}")))?;
        if !(MIN_VOLUME_PROTO_VERSION..=MAX_VOLUME_PROTO_VERSION).contains(&version) {
            return Err(PagerError::UnsupportedVersion {
                found: version,
                min: MIN_VOLUME_PROTO_VERSION,
                max: MAX_VOLUME_PROTO_VERSION,
            });
        }
        let msg_type = r
            .get_u16()
            .map_err(|e| PagerError::InvalidRequest(format!("RVVM header truncated: {e}")))?;
        let body_len = r
            .get_u32()
            .map_err(|e| PagerError::InvalidRequest(format!("RVVM header truncated: {e}")))?
            as usize;
        let _corr = r
            .get_u64()
            .map_err(|e| PagerError::InvalidRequest(format!("RVVM header truncated: {e}")))?;
        let expected = VOLUME_FRAME_HEADER_LEN
            .checked_add(body_len)
            .ok_or_else(|| PagerError::InvalidRequest("RVVM frame length overflow".into()))?;
        if r.remaining() != body_len {
            return Err(PagerError::InvalidRequest(format!(
                "volume relay payload length mismatch: got {}, header declares {expected}",
                payload.len()
            )));
        }

        match msg_type {
            MSG_HELLO => {
                if r.remaining() != 4 {
                    return Err(PagerError::InvalidRequest(format!(
                        "RVVM Hello payload must be 4 bytes, got {}",
                        r.remaining()
                    )));
                }
                Ok(InspectedFrame::Hello)
            }
            MSG_REQUEST => {
                if r.remaining() < 18 {
                    return Err(PagerError::InvalidRequest(format!(
                        "RVVM Request body too short: {} < 18",
                        r.remaining()
                    )));
                }
                let session_id = r.get_u64().map_err(|e| {
                    PagerError::InvalidRequest(format!("RVVM request truncated: {e}"))
                })?;
                let env_seq = r.get_u64().map_err(|e| {
                    PagerError::InvalidRequest(format!("RVVM request truncated: {e}"))
                })?;
                if env_seq != seq {
                    return Err(PagerError::InvalidRequest(format!(
                        "RVVM envelope seq {env_seq} does not match relay seq {seq}"
                    )));
                }
                let req_tag = r.get_u16().map_err(|e| {
                    PagerError::InvalidRequest(format!("RVVM request truncated: {e}"))
                })?;

                match req_tag {
                    REQ_OPEN_SESSION | REQ_OPEN_SNAPSHOT_SESSION => {
                        // OpenSession layout: volume_id(8) + tenant_id(8) + job_id(10) + placement_epoch(8) + client_instance(8) + held_leases(...)
                        // OpenSnapshotSession layout: volume_id(8) + tenant_id(8) + job_id(10) + placement_epoch(8) + client_instance(8) + snapshot_root(BlobId::WIRE_LEN = 33)
                        let min_len = if req_tag == REQ_OPEN_SNAPSHOT_SESSION {
                            42 + rvisor_protocol::BlobId::WIRE_LEN
                        } else {
                            42
                        };
                        if r.remaining() < min_len {
                            return Err(PagerError::InvalidRequest(
                                "RVVM OpenSession payload truncated".into(),
                            ));
                        }
                        let req_vol = r.get_u64().map_err(|_| {
                            PagerError::InvalidRequest("RVVM OpenSession payload truncated".into())
                        })?;
                        let _req_tenant = r.get_u64().map_err(|_| {
                            PagerError::InvalidRequest("RVVM OpenSession payload truncated".into())
                        })?;
                        let req_job = JobId::from_le_bytes(
                            r.get_exact::<{ JobId::WIRE_LEN }>().map_err(|_| {
                                PagerError::InvalidRequest(
                                    "RVVM OpenSession payload truncated".into(),
                                )
                            })?,
                        );
                        let req_epoch = PlacementEpoch(r.get_u64().map_err(|_| {
                            PagerError::InvalidRequest("RVVM OpenSession payload truncated".into())
                        })?);
                        if req_vol != volume_id || req_job != job_id || req_epoch != epoch {
                            return Err(PagerError::Unauthorized(format!(
                                "OpenSession identity mismatch: frame=(vol={req_vol}, job={req_job:?}, epoch={}) != registered=(vol={volume_id}, job={job_id:?}, epoch={})",
                                req_epoch.0, epoch.0
                            )));
                        }
                        Ok(InspectedFrame::OpenSession)
                    }
                    REQ_ANNOUNCE_PAUSE => {
                        // Layout: job_id(10) + until_unix_ms(8)
                        if r.remaining() < 18 {
                            return Err(PagerError::InvalidRequest(
                                "RVVM AnnouncePause payload truncated".into(),
                            ));
                        }
                        let req_job = JobId::from_le_bytes(
                            r.get_exact::<{ JobId::WIRE_LEN }>().map_err(|_| {
                                PagerError::InvalidRequest(
                                    "RVVM AnnouncePause payload truncated".into(),
                                )
                            })?,
                        );
                        if req_job != job_id {
                            return Err(PagerError::Unauthorized(format!(
                                "AnnouncePause job mismatch: frame={req_job:?} != registered={job_id:?}"
                            )));
                        }
                        let owned = self
                            .sessions
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_owned_by(session_id, job_id, volume_id);
                        if !owned {
                            return Err(PagerError::Unauthorized(format!(
                                "sandbox {job_id:?} does not own volume {volume_id} session {session_id} for AnnouncePause"
                            )));
                        }
                        Ok(InspectedFrame::AnnouncePause)
                    }
                    REQ_POLL_RECALLS | REQ_WAIT_RECALLS => {
                        // PollRecalls layout: volume_id(8) + job_id(10)
                        // WaitRecalls layout: volume_id(8) + job_id(10) + timeout_ms(4)
                        let min_len = if req_tag == REQ_WAIT_RECALLS { 22 } else { 18 };
                        if r.remaining() < min_len {
                            return Err(PagerError::InvalidRequest(
                                "RVVM PollRecalls payload truncated".into(),
                            ));
                        }
                        let req_vol = r.get_u64().map_err(|_| {
                            PagerError::InvalidRequest("RVVM PollRecalls payload truncated".into())
                        })?;
                        let req_job = JobId::from_le_bytes(
                            r.get_exact::<{ JobId::WIRE_LEN }>().map_err(|_| {
                                PagerError::InvalidRequest(
                                    "RVVM PollRecalls payload truncated".into(),
                                )
                            })?,
                        );
                        if req_vol != volume_id || req_job != job_id {
                            return Err(PagerError::Unauthorized(format!(
                                "PollRecalls identity mismatch: frame=(vol={req_vol}, job={req_job:?}) != registered=(vol={volume_id}, job={job_id:?})"
                            )));
                        }
                        let owned = self
                            .sessions
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_owned_by(session_id, job_id, volume_id);
                        if !owned {
                            return Err(PagerError::Unauthorized(format!(
                                "sandbox {job_id:?} does not own volume {volume_id} session {session_id} for PollRecalls"
                            )));
                        }
                        Ok(InspectedFrame::PollRecalls)
                    }
                    REQ_SNAPSHOT_VOLUME => {
                        // Layout: volume_id(8) + quiesce(1)
                        if r.remaining() < 9 {
                            return Err(PagerError::InvalidRequest(
                                "RVVM SnapshotVolume payload truncated".into(),
                            ));
                        }
                        let req_vol = r.get_u64().map_err(|_| {
                            PagerError::InvalidRequest(
                                "RVVM SnapshotVolume payload truncated".into(),
                            )
                        })?;
                        if req_vol != volume_id {
                            return Err(PagerError::Unauthorized(format!(
                                "SnapshotVolume volume mismatch: frame={req_vol} != registered={volume_id}"
                            )));
                        }
                        let owned = self
                            .sessions
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_owned_by(session_id, job_id, volume_id);
                        if !owned {
                            return Err(PagerError::Unauthorized(format!(
                                "sandbox {job_id:?} does not own volume {volume_id} session {session_id} for SnapshotVolume"
                            )));
                        }
                        Ok(InspectedFrame::SessionOp { seq: env_seq })
                    }
                    REQ_LOOKUP..=REQ_REPORT_RECALL_PROGRESS
                    | REQ_CHECK_WRITABLE_SHARED_MMAP
                    | REQ_SYMLINK
                    | REQ_GET_EXTENTS
                    | REQ_QUERY_LOCK => {
                        let owned = self
                            .sessions
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_owned_by(session_id, job_id, volume_id);
                        if !owned {
                            return Err(PagerError::Unauthorized(format!(
                                "sandbox {job_id:?} does not own volume {volume_id} session {session_id}"
                            )));
                        }
                        Ok(InspectedFrame::SessionOp { seq: env_seq })
                    }
                    other => Err(PagerError::Unauthorized(format!(
                        "sandbox {job_id:?} is not permitted to invoke volume request tag {other}"
                    ))),
                }
            }
            other => Err(PagerError::InvalidRequest(format!(
                "unexpected outbound RVVM message type {other}"
            ))),
        }
    }

    fn parse_session_opened_id(reply: &[u8]) -> Option<u64> {
        let mut r = BinReader::new(reply);
        let _magic = r.get_exact::<4>().ok()?;
        let _version = r.get_u16().ok()?;
        if r.get_u16().ok()? != MSG_RESPONSE {
            return None;
        }
        let _body_len = r.get_u32().ok()?;
        let _corr = r.get_u64().ok()?;
        // Response::Ok (tag 0) + VolumeResponse::SessionOpened (u16 tag 4) + session_id (u64)
        if r.get_u8().ok()? != 0 || r.get_u16().ok()? != RESP_SESSION_OPENED {
            return None;
        }
        r.get_u64().ok()
    }

    fn refresh_deadline_timeouts(
        stream: &RelayStream,
        deadline: Instant,
        stage: &str,
    ) -> Result<(), RoundTripError> {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(RoundTripError::TimedOut(io::Error::new(
                ErrorKind::TimedOut,
                format!("volume relay RPC timed out before {stage}"),
            )));
        }
        stream.set_timeouts(rem);
        Ok(())
    }

    fn round_trip_on(
        stream: &mut RelayStream,
        frame: &[u8],
        deadline: Instant,
    ) -> Result<Vec<u8>, RoundTripError> {
        Self::refresh_deadline_timeouts(stream, deadline, "write")?;
        stream.write_all(frame).map_err(classify_write_err)?;
        stream.flush().map_err(classify_write_err)?;

        Self::refresh_deadline_timeouts(stream, deadline, "header read")?;
        let mut hdr = [0u8; VOLUME_FRAME_HEADER_LEN];
        stream.read_exact(&mut hdr).map_err(classify_read_err)?;
        let mut hdr_reader = BinReader::new(&hdr);
        let reply_magic = hdr_reader.get_exact::<4>().expect("4 magic bytes");
        if reply_magic != VOLUME_FRAME_MAGIC {
            return Err(RoundTripError::Protocol(PagerError::Protocol(format!(
                "invalid RVVM reply magic from volume server: {reply_magic:?}"
            ))));
        }
        let _reply_version = hdr_reader.get_u16().expect("2 version bytes");
        let _reply_msg_type = hdr_reader.get_u16().expect("2 msg_type bytes");
        let body_len = hdr_reader.get_u32().expect("4 body_len bytes") as usize;
        let reply_corr = hdr_reader.get_exact::<8>().expect("8 corr bytes");
        if reply_corr.as_slice() != &frame[12..20] {
            return Err(RoundTripError::Protocol(PagerError::Protocol(
                "RVVM reply correlation_id mismatch".into(),
            )));
        }
        let total_len = VOLUME_FRAME_HEADER_LEN
            .checked_add(body_len)
            .ok_or_else(|| {
                RoundTripError::Protocol(PagerError::Protocol("RVVM reply length overflow".into()))
            })?;
        if total_len > MAX_VOLUME_RELAY_PAYLOAD {
            return Err(RoundTripError::Protocol(PagerError::Protocol(format!(
                "RVVM reply frame {total_len} bytes exceeds pager relay limit {MAX_VOLUME_RELAY_PAYLOAD}"
            ))));
        }

        Self::refresh_deadline_timeouts(stream, deadline, "body read")?;
        let mut reply = Vec::with_capacity(total_len);
        reply.extend_from_slice(&hdr);
        reply.resize(total_len, 0);
        stream
            .read_exact(&mut reply[VOLUME_FRAME_HEADER_LEN..])
            .map_err(classify_read_err)?;
        Ok(reply)
    }
}

fn classify_write_err(err: io::Error) -> RoundTripError {
    if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
        RoundTripError::TimedOut(err)
    } else {
        RoundTripError::WriteIo(err)
    }
}

fn classify_read_err(err: io::Error) -> RoundTripError {
    if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
        RoundTripError::TimedOut(err)
    } else {
        RoundTripError::ReadIo(err)
    }
}

/// If `reply` is an `RVVM` `Response::Err(WireVolumeError { code: 27, message })` (`NotLeader`),
/// return `Some(optional_leader_hint)`; otherwise return `None`.
fn parse_not_leader_reply(reply: &[u8]) -> Option<Option<String>> {
    let mut r = BinReader::new(reply);
    let _magic = r.get_exact::<4>().ok()?;
    let _version = r.get_u16().ok()?;
    if r.get_u16().ok()? != MSG_RESPONSE {
        return None;
    }
    let _body_len = r.get_u32().ok()?;
    let _corr = r.get_u64().ok()?;
    // Response::Err tag = 1, code: u16, msg_len: u32, msg: [u8; msg_len]
    if r.get_u8().ok()? != 1 {
        return None;
    }
    if r.get_u16().ok()? != WIRE_CODE_NOT_LEADER {
        return None;
    }
    let msg_len = r.get_u32().ok()? as usize;
    if r.remaining() != msg_len {
        return Some(None);
    }
    let Ok(msg) = std::str::from_utf8(r.get_slice(msg_len).ok()?) else {
        return Some(None);
    };
    let hint = msg
        .split_once("(leader hint: ")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .filter(|h| !h.is_empty())
        .map(str::to_owned);
    Some(hint)
}

enum EndpointAttempt {
    Reply(Vec<u8>),
    /// Connect failed before any bytes were transmitted — safe to try another endpoint for all frames.
    ConnectIo(io::Error),
    /// Socket I/O error during write/read on a fresh connection — retryable on another endpoint only
    /// when `inspected.is_idempotent_retryable()`.
    RoundTripIo(io::Error),
    /// Non-retryable timeout or protocol error.
    Fatal(PagerError),
}

impl SocketVolumeRelayBackend {
    fn try_endpoint(
        &self,
        idx: usize,
        inspected: InspectedFrame,
        payload: &[u8],
        deadline: Instant,
    ) -> EndpointAttempt {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return EndpointAttempt::Fatal(PagerError::Io(io::Error::new(
                ErrorKind::TimedOut,
                "volume relay RPC timed out",
            )));
        }

        // Try a pooled connection first (never holding the pool lock across network I/O).
        if let Some(mut pooled) = self.pop_pooled(idx) {
            match Self::round_trip_on(&mut pooled, payload, deadline) {
                Ok(reply) => {
                    self.return_pooled(idx, pooled);
                    return EndpointAttempt::Reply(reply);
                }
                Err(RoundTripError::WriteIo(_)) => {
                    // Dead idle pooled socket failed before reply; reconnect and retry once.
                }
                Err(RoundTripError::ReadIo(_)) if inspected.is_idempotent_retryable() => {
                    // Idempotent request lost its pooled socket; reconnect and retry once.
                }
                Err(other) => {
                    // Do not return broken/timed-out/desynced stream to pool; do not blindly retry.
                    return EndpointAttempt::Fatal(other.into());
                }
            }
        }

        let rem_connect = deadline.saturating_duration_since(Instant::now());
        if rem_connect.is_zero() {
            return EndpointAttempt::Fatal(PagerError::Io(io::Error::new(
                ErrorKind::TimedOut,
                "volume relay RPC timed out before connect",
            )));
        }
        let connect_budget = if self.endpoints.len() > 1 {
            (rem_connect / 2)
                .max(Duration::from_millis(50))
                .min(rem_connect)
                .min(Duration::from_secs(5))
        } else {
            rem_connect
        };
        let mut fresh =
            match RelayStream::connect(&self.endpoints[idx], connect_budget, self.tls.as_ref()) {
                Ok(s) => s,
                Err(e) => return EndpointAttempt::ConnectIo(e),
            };
        match Self::round_trip_on(&mut fresh, payload, deadline) {
            Ok(reply) => {
                self.return_pooled(idx, fresh);
                EndpointAttempt::Reply(reply)
            }
            Err(RoundTripError::WriteIo(e) | RoundTripError::ReadIo(e)) => {
                EndpointAttempt::RoundTripIo(e)
            }
            Err(other) => EndpointAttempt::Fatal(other.into()),
        }
    }
}

impl VolumeRelayBackend for SocketVolumeRelayBackend {
    fn forward(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        epoch: PlacementEpoch,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        let inspected = self.authorize_outbound_frame(job_id, epoch, volume_id, seq, payload)?;
        // Stamp the worker-registered authoritative `tenant_id` into `OpenSession` frames,
        // unconditionally overwriting whatever bytes the untrusted sandbox wrote.
        let outbound: Cow<'_, [u8]> = if inspected == InspectedFrame::OpenSession {
            let mut buf = payload.to_vec();
            buf[OPEN_SESSION_TENANT_OFFSET..OPEN_SESSION_TENANT_OFFSET + 8]
                .copy_from_slice(&tenant_id.to_le_bytes());
            Cow::Owned(buf)
        } else {
            Cow::Borrowed(payload)
        };
        let open_token = (inspected == InspectedFrame::OpenSession).then(|| {
            self.sessions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .begin_open(job_id)
        });
        let deadline = Instant::now() + self.timeout;
        let n = self.endpoints.len();

        let result: Result<Vec<u8>, PagerError> = (|| {
            if n == 1 {
                return match self.try_endpoint(0, inspected, &outbound, deadline) {
                    EndpointAttempt::Reply(reply) => Ok(reply),
                    EndpointAttempt::ConnectIo(e) | EndpointAttempt::RoundTripIo(e) => {
                        Err(PagerError::Io(e))
                    }
                    EndpointAttempt::Fatal(err) => Err(err),
                };
            }

            let mut last_not_leader: Option<Vec<u8>> = None;
            let mut last_io_err: Option<io::Error> = None;

            for round in 0..MAX_FAILOVER_ROUNDS {
                let start_idx = self.active_idx.load(Ordering::Relaxed) % n;
                let mut tried = vec![false; n];
                let mut next_idx: Option<usize> = Some(start_idx);
                let mut saw_not_leader_this_round = false;

                while let Some(idx) = next_idx {
                    tried[idx] = true;
                    let mut hinted_idx: Option<usize> = None;

                    match self.try_endpoint(idx, inspected, &outbound, deadline) {
                        EndpointAttempt::Reply(reply) => {
                            if let Some(hint) = parse_not_leader_reply(&reply) {
                                saw_not_leader_this_round = true;
                                last_not_leader = Some(reply);
                                if let Some(hint_str) = hint
                                    && let Some(target) =
                                        self.resolve_configured_hint_idx(&hint_str)
                                    && !tried[target]
                                {
                                    hinted_idx = Some(target);
                                }
                            } else {
                                self.active_idx.store(idx, Ordering::Relaxed);
                                return Ok(reply);
                            }
                        }
                        EndpointAttempt::ConnectIo(e) => {
                            last_io_err = Some(e);
                        }
                        EndpointAttempt::RoundTripIo(e) => {
                            if inspected.is_idempotent_retryable() {
                                last_io_err = Some(e);
                            } else {
                                return Err(PagerError::Io(e));
                            }
                        }
                        EndpointAttempt::Fatal(err) => return Err(err),
                    }

                    next_idx = hinted_idx.or_else(|| {
                        (1..=n)
                            .map(|off| (idx + off) % n)
                            .find(|&cand| !tried[cand])
                    });
                }

                if !saw_not_leader_this_round {
                    break;
                }
                if round + 1 < MAX_FAILOVER_ROUNDS {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let backoff = Duration::from_millis(
                        FAILOVER_ROUND_BACKOFF_MS.saturating_mul((round + 1) as u64),
                    )
                    .min(remaining);
                    thread::sleep(backoff);
                }
            }

            if let Some(reply) = last_not_leader {
                return Ok(reply);
            }
            Err(PagerError::Io(last_io_err.unwrap_or_else(|| {
                io::Error::new(
                    ErrorKind::TimedOut,
                    "volume relay failover exhausted all endpoints",
                )
            })))
        })();

        if let Some(tok) = open_token {
            let sid = result
                .as_ref()
                .ok()
                .and_then(|r| Self::parse_session_opened_id(r));
            self.sessions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .finish_open(tok, job_id, volume_id, sid);
        }
        result
    }

    fn revoke_sandbox(&self, job_id: JobId) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .revoke_job(job_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ownership_keeps_newer_session_id_on_out_of_order_open_replies() {
        let mut own = SessionOwnership::default();
        let job = JobId::new(1, 77);
        let vol = 42u64;

        let tok_older = own.begin_open(job);
        let tok_newer = own.begin_open(job);

        // Newer session reply arrives first, older (fenced) reply arrives second.
        own.finish_open(tok_newer, job, vol, Some(20));
        own.finish_open(tok_older, job, vol, Some(10));

        assert!(
            own.is_owned_by(20, job, vol),
            "newer session id must remain owned when older reply arrives out of order"
        );
        assert!(
            !own.is_owned_by(10, job, vol),
            "older out-of-order session id must not replace newer session id"
        );
    }
}
