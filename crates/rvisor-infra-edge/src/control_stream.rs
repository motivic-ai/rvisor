//! T7c Resumable Exec & PTY Stream Router (Hazard B:F4.4).
//!
//! Responsibilities:
//! - Authenticates client session requests using HMAC-SHA256 tokens before routing.
//! - Derives each sandbox's dedicated control-plane IPv6 address under a separate
//!   `/48` control prefix (`control_prefix/48 + job_id (80 bits)`), isolated from
//!   guest data traffic and demultiplexed before any in-sandbox packet filter.
//! - Supports exact byte-offset resumable streams keyed by
//!   `(session_id, client_ack_offset, server_ack_offset)` with bounded replay buffers
//!   so clients reconnecting after a sandbox live move or an edge restart resume with
//!   zero lost bytes and zero duplicated bytes.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, PlacementEpoch, TenantId};

use crate::crypto::{hmac_sha256, verify_hmac_sha256};
use crate::router::{LocationLookup, LookupResult};

/// Default dedicated `/48` IPv6 prefix for warden control endpoints (distinct from guest data prefix).
/// Matches `rvisor-kernel-net`'s `DEFAULT_CONTROL_PREFIX` (`fd00:7276:0001::/48`).
pub const DEFAULT_CONTROL_PREFIX_48: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x01];

/// Default bounded replay buffer capacity per stream direction (1 MiB).
pub const DEFAULT_MAX_REPLAY_BYTES: usize = 1024 * 1024;

/// Maximum single frame payload size (256 KiB).
pub const MAX_CONTROL_FRAME_PAYLOAD: usize = 256 * 1024;

/// Derive a sandbox's dedicated control-plane IPv6 address from `control_prefix_48` (6 bytes)
/// and `job_id` (10 bytes = 80 bits in big-endian network byte order: `shard_be || sequence_be`).
pub const fn derive_control_ipv6(control_prefix_48: [u8; 6], job_id: JobId) -> Ipv6Addr {
    let shard = job_id.shard.to_be_bytes();
    let seq = job_id.sequence.to_be_bytes();
    Ipv6Addr::from_bits(u128::from_be_bytes([
        control_prefix_48[0],
        control_prefix_48[1],
        control_prefix_48[2],
        control_prefix_48[3],
        control_prefix_48[4],
        control_prefix_48[5],
        shard[0],
        shard[1],
        seq[0],
        seq[1],
        seq[2],
        seq[3],
        seq[4],
        seq[5],
        seq[6],
        seq[7],
    ]))
}

/// Extract [`JobId`] if `addr` falls under `control_prefix_48`.
pub fn extract_sandbox_from_control_ipv6(
    control_prefix_48: [u8; 6],
    addr: Ipv6Addr,
) -> Option<JobId> {
    let octets = addr.octets();
    if octets[0..6] != control_prefix_48 {
        return None;
    }
    let shard = u16::from_be_bytes([octets[6], octets[7]]);
    let sequence = u64::from_be_bytes([
        octets[8], octets[9], octets[10], octets[11], octets[12], octets[13], octets[14],
        octets[15],
    ]);
    Some(JobId::new(shard, sequence))
}

/// Kind of interactive control stream attached to a sandbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ControlStreamKind {
    Exec = 1,
    Pty = 2,
}

impl ControlStreamKind {
    fn from_u8(v: u8) -> Result<Self, ControlStreamError> {
        match v {
            1 => Ok(Self::Exec),
            2 => Ok(Self::Pty),
            _ => Err(ControlStreamError::MalformedFrame),
        }
    }
}

/// Errors produced by control-stream authentication, framing, or resumption.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlStreamError {
    AuthenticationFailed,
    TokenExpired,
    SandboxNotFound,
    ReplayWindowExceeded {
        requested_offset: u64,
        oldest_available_offset: u64,
    },
    OutOfOrderGap {
        expected: u64,
        received: u64,
    },
    MalformedFrame,
    RemoteError {
        code: u16,
        message: String,
    },
    Io(String),
}

impl fmt::Display for ControlStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "control stream error: {self:?}")
    }
}

impl std::error::Error for ControlStreamError {}

impl From<io::Error> for ControlStreamError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// HMAC-SHA256 signed authentication token authorizing an exec or PTY control session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlAuthToken {
    pub session_id: u128,
    pub job_id: JobId,
    pub tenant_id: TenantId,
    pub expires_at_unix_ms: u64,
    pub kind: ControlStreamKind,
    pub mac: [u8; 32],
}

impl ControlAuthToken {
    /// Fixed wire size: `16 + 10 + 8 + 8 + 1 + 32 = 75` bytes.
    pub const WIRE_LEN: usize = 75;

    /// Mint and sign a new authentication token with `auth_key`.
    pub fn sign(
        auth_key: &[u8],
        session_id: u128,
        job_id: JobId,
        tenant_id: TenantId,
        expires_at_unix_ms: u64,
        kind: ControlStreamKind,
    ) -> Self {
        let mut token = Self {
            session_id,
            job_id,
            tenant_id,
            expires_at_unix_ms,
            kind,
            mac: [0u8; 32],
        };
        let body = token.canonical_body();
        token.mac = hmac_sha256(auth_key, &body);
        token
    }

    /// Verify the HMAC-SHA256 tag in constant time and check expiration against `now_unix_ms`.
    pub fn verify(&self, auth_key: &[u8], now_unix_ms: u64) -> Result<(), ControlStreamError> {
        let body = self.canonical_body();
        if !verify_hmac_sha256(auth_key, &body, &self.mac) {
            return Err(ControlStreamError::AuthenticationFailed);
        }
        if now_unix_ms > self.expires_at_unix_ms {
            return Err(ControlStreamError::TokenExpired);
        }
        Ok(())
    }

    fn canonical_body(&self) -> [u8; 43] {
        let mut buf = [0u8; 43];
        buf[0..16].copy_from_slice(&self.session_id.to_le_bytes());
        buf[16..26].copy_from_slice(&self.job_id.to_le_bytes());
        buf[26..34].copy_from_slice(&self.tenant_id.to_le_bytes());
        buf[34..42].copy_from_slice(&self.expires_at_unix_ms.to_le_bytes());
        buf[42] = self.kind as u8;
        buf
    }

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..43].copy_from_slice(&self.canonical_body());
        out[43..75].copy_from_slice(&self.mac);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ControlStreamError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(ControlStreamError::MalformedFrame);
        }
        let session_id = u128::from_le_bytes(bytes[0..16].try_into().unwrap());
        let job_id = JobId::from_le_bytes(bytes[16..26].try_into().unwrap());
        let tenant_id = u64::from_le_bytes(bytes[26..34].try_into().unwrap());
        let expires_at_unix_ms = u64::from_le_bytes(bytes[34..42].try_into().unwrap());
        let kind = ControlStreamKind::from_u8(bytes[42])?;
        let mac: [u8; 32] = bytes[43..75].try_into().unwrap();
        Ok(Self {
            session_id,
            job_id,
            tenant_id,
            expires_at_unix_ms,
            kind,
            mac,
        })
    }
}

// ===========================================================================
// Resumable Byte Stream Engine (Exact Offset Replay & Deduplication)
// ===========================================================================

/// Serializable per-direction byte-stream state with bounded replay buffer.
///
/// Survives sandbox live moves (migrated inside transient manifest) and edge restarts.
#[derive(Clone, Debug)]
pub struct ResumableByteStream {
    pub session_id: u128,
    pub max_replay_bytes: usize,
    /// Lowest byte offset still retained in `replay_buf`.
    send_base_offset: u64,
    /// Next byte offset to assign when enqueueing outbound bytes.
    send_next_offset: u64,
    /// Highest contiguous byte offset acknowledged by peer.
    peer_ack_offset: u64,
    /// Bounded outbound replay window covering `[send_base_offset .. send_next_offset)`.
    replay_buf: VecDeque<u8>,
    /// Next contiguous byte offset expected from peer (all bytes `< recv_next_offset` delivered).
    recv_next_offset: u64,
}

impl ResumableByteStream {
    pub fn new(session_id: u128, max_replay_bytes: usize) -> Self {
        Self {
            session_id,
            max_replay_bytes: max_replay_bytes.max(1),
            send_base_offset: 0,
            send_next_offset: 0,
            peer_ack_offset: 0,
            replay_buf: VecDeque::new(),
            recv_next_offset: 0,
        }
    }

    pub const fn send_base_offset(&self) -> u64 {
        self.send_base_offset
    }

    pub const fn send_next_offset(&self) -> u64 {
        self.send_next_offset
    }

    pub const fn peer_ack_offset(&self) -> u64 {
        self.peer_ack_offset
    }

    pub const fn recv_next_offset(&self) -> u64 {
        self.recv_next_offset
    }

    pub fn buffered_replay_len(&self) -> usize {
        self.replay_buf.len()
    }

    /// Record outbound bytes and return the starting `seq_offset` for transmission.
    pub fn enqueue_outbound(&mut self, data: &[u8]) -> u64 {
        let start_offset = self.send_next_offset;
        if data.is_empty() {
            return start_offset;
        }
        self.replay_buf.extend(data.iter().copied());
        self.send_next_offset = self.send_next_offset.saturating_add(data.len() as u64);

        // Enforce replay buffer bound by evicting oldest bytes if needed.
        if self.replay_buf.len() > self.max_replay_bytes {
            let excess = self.replay_buf.len() - self.max_replay_bytes;
            self.replay_buf.drain(..excess);
            self.send_base_offset = self.send_base_offset.saturating_add(excess as u64);
        }
        start_offset
    }

    /// Prune outbound replay bytes acknowledged by peer (`< ack_offset`).
    pub fn apply_peer_ack(&mut self, ack_offset: u64) {
        if ack_offset <= self.peer_ack_offset {
            return;
        }
        let clamped = ack_offset.min(self.send_next_offset);
        self.peer_ack_offset = clamped;
        if clamped > self.send_base_offset {
            let to_drop = (clamped - self.send_base_offset) as usize;
            let drop_actual = to_drop.min(self.replay_buf.len());
            self.replay_buf.drain(..drop_actual);
            self.send_base_offset = self.send_base_offset.saturating_add(drop_actual as u64);
        }
    }

    /// Extract exact bytes `[from_offset .. send_next_offset)` for replay on reconnect.
    pub fn replay_from(&self, from_offset: u64) -> Result<Vec<u8>, ControlStreamError> {
        if from_offset < self.send_base_offset {
            return Err(ControlStreamError::ReplayWindowExceeded {
                requested_offset: from_offset,
                oldest_available_offset: self.send_base_offset,
            });
        }
        if from_offset >= self.send_next_offset {
            return Ok(Vec::new());
        }
        let skip = (from_offset - self.send_base_offset) as usize;
        let out: Vec<u8> = self.replay_buf.iter().skip(skip).copied().collect();
        Ok(out)
    }

    /// Accept an inbound `Data { seq_offset, payload }` chunk, deduplicating any already-received
    /// bytes and returning ONLY the exact contiguous new bytes to deliver to the application.
    pub fn receive_inbound(
        &mut self,
        seq_offset: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, ControlStreamError> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let end_offset = seq_offset.saturating_add(payload.len() as u64);
        if end_offset <= self.recv_next_offset {
            // Pure duplicate retransmission -> drop silently, zero duplication.
            return Ok(Vec::new());
        }
        if seq_offset > self.recv_next_offset {
            return Err(ControlStreamError::OutOfOrderGap {
                expected: self.recv_next_offset,
                received: seq_offset,
            });
        }
        // seq_offset <= recv_next_offset < end_offset: slice off any overlapping prefix.
        let overlap = (self.recv_next_offset - seq_offset) as usize;
        let fresh = payload[overlap..].to_vec();
        self.recv_next_offset = end_offset;
        Ok(fresh)
    }
}

// ===========================================================================
// Binary Control Stream Framing Protocol
// ===========================================================================

const FRAME_TAG_OPEN: u8 = 1;
const FRAME_TAG_OPEN_ACK: u8 = 2;
const FRAME_TAG_DATA: u8 = 3;
const FRAME_TAG_ACK: u8 = 4;
const FRAME_TAG_RESIZE_PTY: u8 = 5;
const FRAME_TAG_CLOSE: u8 = 6;
const FRAME_TAG_ERROR: u8 = 7;

/// Wire frames carried over the resumable exec/PTY control stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlFrame {
    /// Open or resume a session from `(client_ack_offset, client_send_offset)`.
    Open {
        token: ControlAuthToken,
        client_ack_offset: u64,
        client_send_offset: u64,
    },
    /// Server confirmation carrying `server_ack_offset` and the derived control-plane IPv6 address.
    OpenAck {
        session_id: u128,
        server_ack_offset: u64,
        server_send_offset: u64,
        control_ipv6: Ipv6Addr,
        epoch: PlacementEpoch,
    },
    /// Ordered stream bytes starting at `seq_offset`.
    Data { seq_offset: u64, payload: Vec<u8> },
    /// Cumulative byte-offset acknowledgement.
    Ack { ack_offset: u64 },
    /// PTY terminal window resize event.
    ResizePty { cols: u16, rows: u16 },
    /// Clean session completion with exit status.
    Close { exit_code: i32 },
    /// Protocol or authentication error.
    Error { code: u16, message: String },
}

impl ControlFrame {
    /// Write a length-prefixed frame `[tag: u8][body_len: u32 LE][body]` to `w`.
    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), ControlStreamError> {
        let mut body = Vec::new();
        let tag = match self {
            Self::Open {
                token,
                client_ack_offset,
                client_send_offset,
            } => {
                body.extend_from_slice(&token.encode());
                body.extend_from_slice(&client_ack_offset.to_le_bytes());
                body.extend_from_slice(&client_send_offset.to_le_bytes());
                FRAME_TAG_OPEN
            }
            Self::OpenAck {
                session_id,
                server_ack_offset,
                server_send_offset,
                control_ipv6,
                epoch,
            } => {
                body.extend_from_slice(&session_id.to_le_bytes());
                body.extend_from_slice(&server_ack_offset.to_le_bytes());
                body.extend_from_slice(&server_send_offset.to_le_bytes());
                body.extend_from_slice(&control_ipv6.octets());
                body.extend_from_slice(&epoch.0.to_le_bytes());
                FRAME_TAG_OPEN_ACK
            }
            Self::Data {
                seq_offset,
                payload,
            } => {
                if payload.len() > MAX_CONTROL_FRAME_PAYLOAD {
                    return Err(ControlStreamError::MalformedFrame);
                }
                body.extend_from_slice(&seq_offset.to_le_bytes());
                body.extend_from_slice(payload);
                FRAME_TAG_DATA
            }
            Self::Ack { ack_offset } => {
                body.extend_from_slice(&ack_offset.to_le_bytes());
                FRAME_TAG_ACK
            }
            Self::ResizePty { cols, rows } => {
                body.extend_from_slice(&cols.to_le_bytes());
                body.extend_from_slice(&rows.to_le_bytes());
                FRAME_TAG_RESIZE_PTY
            }
            Self::Close { exit_code } => {
                body.extend_from_slice(&exit_code.to_le_bytes());
                FRAME_TAG_CLOSE
            }
            Self::Error { code, message } => {
                body.extend_from_slice(&code.to_le_bytes());
                body.extend_from_slice(message.as_bytes());
                FRAME_TAG_ERROR
            }
        };

        let mut hdr = [0u8; 5];
        hdr[0] = tag;
        hdr[1..5].copy_from_slice(&(body.len() as u32).to_le_bytes());
        w.write_all(&hdr)?;
        w.write_all(&body)?;
        w.flush()?;
        Ok(())
    }

    /// Read one length-prefixed frame from `r`.
    pub fn read_from<R: Read>(r: &mut R) -> Result<Self, ControlStreamError> {
        let mut hdr = [0u8; 5];
        r.read_exact(&mut hdr)?;
        let tag = hdr[0];
        let body_len = u32::from_le_bytes(hdr[1..5].try_into().unwrap()) as usize;
        if body_len > MAX_CONTROL_FRAME_PAYLOAD + 128 {
            return Err(ControlStreamError::MalformedFrame);
        }
        let mut body = vec![0u8; body_len];
        r.read_exact(&mut body)?;

        match tag {
            FRAME_TAG_OPEN => {
                if body.len() != ControlAuthToken::WIRE_LEN + 16 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let token = ControlAuthToken::decode(&body[..ControlAuthToken::WIRE_LEN])?;
                let client_ack_offset = u64::from_le_bytes(
                    body[ControlAuthToken::WIRE_LEN..ControlAuthToken::WIRE_LEN + 8]
                        .try_into()
                        .unwrap(),
                );
                let client_send_offset = u64::from_le_bytes(
                    body[ControlAuthToken::WIRE_LEN + 8..ControlAuthToken::WIRE_LEN + 16]
                        .try_into()
                        .unwrap(),
                );
                Ok(Self::Open {
                    token,
                    client_ack_offset,
                    client_send_offset,
                })
            }
            FRAME_TAG_OPEN_ACK => {
                if body.len() != 56 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let session_id = u128::from_le_bytes(body[0..16].try_into().unwrap());
                let server_ack_offset = u64::from_le_bytes(body[16..24].try_into().unwrap());
                let server_send_offset = u64::from_le_bytes(body[24..32].try_into().unwrap());
                let octets: [u8; 16] = body[32..48].try_into().unwrap();
                let epoch = PlacementEpoch(u64::from_le_bytes(body[48..56].try_into().unwrap()));
                Ok(Self::OpenAck {
                    session_id,
                    server_ack_offset,
                    server_send_offset,
                    control_ipv6: Ipv6Addr::from(octets),
                    epoch,
                })
            }
            FRAME_TAG_DATA => {
                if body.len() < 8 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let seq_offset = u64::from_le_bytes(body[0..8].try_into().unwrap());
                let payload = body[8..].to_vec();
                Ok(Self::Data {
                    seq_offset,
                    payload,
                })
            }
            FRAME_TAG_ACK => {
                if body.len() != 8 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let ack_offset = u64::from_le_bytes(body[0..8].try_into().unwrap());
                Ok(Self::Ack { ack_offset })
            }
            FRAME_TAG_RESIZE_PTY => {
                if body.len() != 4 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let cols = u16::from_le_bytes(body[0..2].try_into().unwrap());
                let rows = u16::from_le_bytes(body[2..4].try_into().unwrap());
                Ok(Self::ResizePty { cols, rows })
            }
            FRAME_TAG_CLOSE => {
                if body.len() != 4 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let exit_code = i32::from_le_bytes(body[0..4].try_into().unwrap());
                Ok(Self::Close { exit_code })
            }
            FRAME_TAG_ERROR => {
                if body.len() < 2 {
                    return Err(ControlStreamError::MalformedFrame);
                }
                let code = u16::from_le_bytes(body[0..2].try_into().unwrap());
                let message = String::from_utf8_lossy(&body[2..]).into_owned();
                Ok(Self::Error { code, message })
            }
            _ => Err(ControlStreamError::MalformedFrame),
        }
    }
}

// ===========================================================================
// Edge Control Stream Router (Stateless Auth + Location-Based Control Relay)
// ===========================================================================

/// Configuration for [`ControlStreamRouter`].
#[derive(Clone, Debug)]
pub struct ControlRouterConfig {
    pub listen_addr: SocketAddr,
    pub control_prefix_48: [u8; 6],
    pub auth_key: Vec<u8>,
    pub connect_timeout: Duration,
}

/// Metrics tracked by [`ControlStreamRouter`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ControlRouterMetrics {
    pub sessions_opened: u64,
    pub auth_failures: u64,
    pub location_misses: u64,
    pub upstream_errors: u64,
}

/// Edge router authenticating exec/PTY streams and routing them to the target sandbox's
/// dedicated control-endpoint prefix (`control_prefix/48 + job_id`).
///
/// Holds no durable session stream state so edge restarts and sandbox moves are
/// completely transparent to resumable clients.
pub struct ControlStreamRouter {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    metrics: Arc<Mutex<ControlRouterMetrics>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ControlStreamRouter {
    /// Bind `config.listen_addr` (`127.0.0.1:0` in tests) and spawn the control router.
    pub fn start(
        config: ControlRouterConfig,
        location_lookup: Arc<dyn LocationLookup>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let metrics = Arc::new(Mutex::new(ControlRouterMetrics::default()));

        let stop_bg = Arc::clone(&stop);
        let metrics_bg = Arc::clone(&metrics);

        let accept_thread = thread::Builder::new()
            .name("rvisor-control-router".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let cfg = config.clone();
                            let loc = Arc::clone(&location_lookup);
                            let met = Arc::clone(&metrics_bg);
                            let _ = thread::Builder::new()
                                .name("rvisor-control-session".into())
                                .spawn(move || {
                                    handle_control_session(stream, cfg, loc, met);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            })?;

        Ok(Self {
            listen_addr,
            stop,
            metrics,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn metrics(&self) -> ControlRouterMetrics {
        self.metrics.lock().unwrap().clone()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ControlStreamRouter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn handle_control_session(
    mut client: TcpStream,
    config: ControlRouterConfig,
    location_lookup: Arc<dyn LocationLookup>,
    metrics: Arc<Mutex<ControlRouterMetrics>>,
) {
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(5)));

    // 1. Read Open frame and authenticate HMAC-SHA256 token.
    let open_frame = match ControlFrame::read_from(&mut client) {
        Ok(f) => f,
        Err(_) => return,
    };

    let (token, client_ack_offset, client_send_offset) = match open_frame {
        ControlFrame::Open {
            token,
            client_ack_offset,
            client_send_offset,
        } => (token, client_ack_offset, client_send_offset),
        _ => {
            let _ = ControlFrame::Error {
                code: 400,
                message: "expected Open frame".into(),
            }
            .write_to(&mut client);
            return;
        }
    };

    if let Err(err) = token.verify(&config.auth_key, current_unix_ms()) {
        metrics.lock().unwrap().auth_failures += 1;
        let code = match err {
            ControlStreamError::TokenExpired => 401,
            _ => 403,
        };
        let _ = ControlFrame::Error {
            code,
            message: format!("{err}"),
        }
        .write_to(&mut client);
        return;
    }

    // 2. Resolve sandbox's current worker location & derive dedicated control IPv6 address.
    let loc = match location_lookup.lookup_location(token.job_id) {
        LookupResult::Found(l) => l,
        LookupResult::NotFound | LookupResult::Pending => {
            metrics.lock().unwrap().location_misses += 1;
            let _ = ControlFrame::Error {
                code: 404,
                message: "sandbox location unavailable".into(),
            }
            .write_to(&mut client);
            return;
        }
    };
    let control_ipv6 = derive_control_ipv6(config.control_prefix_48, token.job_id);

    // 3. Connect to the target worker's warden control endpoint.
    let mut upstream = match TcpStream::connect_timeout(&loc.worker_addr, config.connect_timeout) {
        Ok(s) => s,
        Err(_) => {
            metrics.lock().unwrap().upstream_errors += 1;
            let _ = ControlFrame::Error {
                code: 502,
                message: "failed to reach warden control endpoint".into(),
            }
            .write_to(&mut client);
            return;
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = client.set_read_timeout(None);

    // 4. Forward Open to warden endpoint, read OpenAck, stamp control_ipv6 + epoch, and return to client.
    let forward_open = ControlFrame::Open {
        token,
        client_ack_offset,
        client_send_offset,
    };
    if forward_open.write_to(&mut upstream).is_err() {
        metrics.lock().unwrap().upstream_errors += 1;
        return;
    }

    let ack = match ControlFrame::read_from(&mut upstream) {
        Ok(ControlFrame::OpenAck {
            session_id,
            server_ack_offset,
            server_send_offset,
            ..
        }) => ControlFrame::OpenAck {
            session_id,
            server_ack_offset,
            server_send_offset,
            control_ipv6,
            epoch: loc.epoch,
        },
        Ok(other) => {
            let _ = other.write_to(&mut client);
            return;
        }
        Err(_) => {
            metrics.lock().unwrap().upstream_errors += 1;
            return;
        }
    };

    if ack.write_to(&mut client).is_err() {
        return;
    }
    metrics.lock().unwrap().sessions_opened += 1;

    // 5. Bidirectional frame relay between client and warden control endpoint.
    let Ok(mut client_r) = client.try_clone() else {
        return;
    };
    let Ok(mut upstream_w) = upstream.try_clone() else {
        return;
    };

    let c2u = thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        loop {
            match client_r.read(&mut buf) {
                Ok(0) => {
                    let _ = upstream_w.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    if upstream_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = upstream_w.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    });

    let mut buf = [0u8; 16_384];
    loop {
        match upstream.read(&mut buf) {
            Ok(0) => {
                let _ = client.shutdown(Shutdown::Write);
                break;
            }
            Ok(n) => {
                if client.write_all(&buf[..n]).is_err() {
                    let _ = upstream.shutdown(Shutdown::Both);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    let _ = c2u.join();
}

// ===========================================================================
// Migratable Warden Control Endpoint & Resumable Client (for E2E & SDK use)
// ===========================================================================

/// Migratable session state held by the warden's control endpoint (travels across sandbox moves).
#[derive(Clone, Debug)]
pub struct WardenSessionState {
    pub stream: ResumableByteStream,
    /// All contiguous client-to-sandbox bytes delivered to the guest process so far.
    pub received_stdin: Vec<u8>,
    /// Last PTY resize observed.
    pub last_pty_size: Option<(u16, u16)>,
}

/// Warden-side resumable control endpoint hosting exec/PTY sessions on the dedicated control prefix.
///
/// Sessions can be exported with [`Self::export_session`] and imported onto a destination worker's
/// [`WardenControlEndpoint::import_session`] to simulate transparent sandbox live migration.
pub struct WardenControlEndpoint {
    listen_addr: SocketAddr,
    sessions: Arc<Mutex<HashMap<u128, WardenSessionState>>>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl WardenControlEndpoint {
    /// Start a warden control endpoint bound to `listen_addr` (`127.0.0.1:0` in tests).
    ///
    /// When `echo_prefix` is `Some(prefix)`, every newly received client byte slice is
    /// transformed into `prefix + bytes` and enqueued on the outbound resumable stream.
    pub fn start(
        listen_addr: SocketAddr,
        control_prefix_48: [u8; 6],
        epoch: PlacementEpoch,
        max_replay_bytes: usize,
        echo_mode: bool,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let sessions: Arc<Mutex<HashMap<u128, WardenSessionState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let sessions_bg = Arc::clone(&sessions);
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("rvisor-warden-ctrl".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let s_map = Arc::clone(&sessions_bg);
                            let _ = thread::spawn(move || {
                                handle_warden_conn(
                                    stream,
                                    s_map,
                                    control_prefix_48,
                                    epoch,
                                    max_replay_bytes,
                                    echo_mode,
                                );
                            });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            sessions,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Push outbound bytes from the guest process (stdout/PTY output) into the resumable session
    /// replay buffer (for example while the client is temporarily disconnected during a move!).
    pub fn enqueue_server_output(&self, session_id: u128, data: &[u8]) -> Option<u64> {
        let mut map = self.sessions.lock().unwrap();
        let st = map.get_mut(&session_id)?;
        Some(st.stream.enqueue_outbound(data))
    }

    /// Snapshot and remove a session to transfer it to a destination worker during a live move.
    pub fn export_session(&self, session_id: u128) -> Option<WardenSessionState> {
        self.sessions.lock().unwrap().remove(&session_id)
    }

    /// Install a migrated session on the target worker.
    pub fn import_session(&self, state: WardenSessionState) {
        self.sessions
            .lock()
            .unwrap()
            .insert(state.stream.session_id, state);
    }

    /// Read a clone of the current session state (for assertions in tests).
    pub fn session_state(&self, session_id: u128) -> Option<WardenSessionState> {
        self.sessions.lock().unwrap().get(&session_id).cloned()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WardenControlEndpoint {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_warden_conn(
    mut sock: TcpStream,
    sessions: Arc<Mutex<HashMap<u128, WardenSessionState>>>,
    control_prefix_48: [u8; 6],
    epoch: PlacementEpoch,
    max_replay_bytes: usize,
    echo_mode: bool,
) {
    let _ = sock.set_nodelay(true);
    let Ok(ControlFrame::Open {
        token,
        client_ack_offset,
        ..
    }) = ControlFrame::read_from(&mut sock)
    else {
        return;
    };

    let sid = token.session_id;
    let control_ipv6 = derive_control_ipv6(control_prefix_48, token.job_id);

    // Prepare OpenAck + exact replay of any bytes >= client_ack_offset.
    let (server_ack_offset, replay_bytes) = {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(sid).or_insert_with(|| WardenSessionState {
            stream: ResumableByteStream::new(sid, max_replay_bytes),
            received_stdin: Vec::new(),
            last_pty_size: None,
        });
        entry.stream.apply_peer_ack(client_ack_offset);
        match entry.stream.replay_from(client_ack_offset) {
            Ok(bytes) => (entry.stream.recv_next_offset(), bytes),
            Err(err) => {
                let _ = ControlFrame::Error {
                    code: 410,
                    message: format!("{err}"),
                }
                .write_to(&mut sock);
                return;
            }
        }
    };

    let open_ack = ControlFrame::OpenAck {
        session_id: sid,
        server_ack_offset,
        server_send_offset: client_ack_offset,
        control_ipv6,
        epoch,
    };
    if open_ack.write_to(&mut sock).is_err() {
        return;
    }

    // Immediately replay every unacknowledged server byte from `client_ack_offset`!
    if !replay_bytes.is_empty()
        && (ControlFrame::Data {
            seq_offset: client_ack_offset,
            payload: replay_bytes,
        })
        .write_to(&mut sock)
        .is_err()
    {
        return;
    }

    // Serve subsequent client frames.
    while let Ok(frame) = ControlFrame::read_from(&mut sock) {
        match frame {
            ControlFrame::Data {
                seq_offset,
                payload,
            } => {
                let reply = {
                    let mut map = sessions.lock().unwrap();
                    let Some(entry) = map.get_mut(&sid) else {
                        break;
                    };
                    match entry.stream.receive_inbound(seq_offset, &payload) {
                        Ok(fresh) => {
                            let new_ack = entry.stream.recv_next_offset();
                            let out_chunk = if !fresh.is_empty() {
                                entry.received_stdin.extend_from_slice(&fresh);
                                if echo_mode {
                                    let out_off = entry.stream.enqueue_outbound(&fresh);
                                    Some((out_off, fresh))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            Ok((new_ack, out_chunk))
                        }
                        Err(err) => Err(err),
                    }
                };

                match reply {
                    Ok((new_ack, out_chunk)) => {
                        let ack_frame = ControlFrame::Ack {
                            ack_offset: new_ack,
                        };
                        if ack_frame.write_to(&mut sock).is_err() {
                            break;
                        }
                        if let Some((out_off, bytes)) = out_chunk
                            && (ControlFrame::Data {
                                seq_offset: out_off,
                                payload: bytes,
                            })
                            .write_to(&mut sock)
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = ControlFrame::Error {
                            code: 409,
                            message: format!("{err}"),
                        }
                        .write_to(&mut sock);
                        break;
                    }
                }
            }
            ControlFrame::Ack { ack_offset } => {
                let mut map = sessions.lock().unwrap();
                if let Some(entry) = map.get_mut(&sid) {
                    entry.stream.apply_peer_ack(ack_offset);
                }
            }
            ControlFrame::ResizePty { cols, rows } => {
                let mut map = sessions.lock().unwrap();
                if let Some(entry) = map.get_mut(&sid) {
                    entry.last_pty_size = Some((cols, rows));
                }
            }
            ControlFrame::Close { .. } => {
                let _ = ControlFrame::Close { exit_code: 0 }.write_to(&mut sock);
                break;
            }
            _ => {}
        }
    }
}

/// Client handle supporting transparent disconnect + reconnect resumption at exact byte offsets.
pub struct ResumableControlClient {
    token: ControlAuthToken,
    stream_state: ResumableByteStream,
    conn: Option<TcpStream>,
    last_control_ipv6: Option<Ipv6Addr>,
    last_epoch: Option<PlacementEpoch>,
}

impl ResumableControlClient {
    pub fn new(token: ControlAuthToken, max_replay_bytes: usize) -> Self {
        let sid = token.session_id;
        Self {
            token,
            stream_state: ResumableByteStream::new(sid, max_replay_bytes),
            conn: None,
            last_control_ipv6: None,
            last_epoch: None,
        }
    }

    /// Connect or reconnect to an edge [`ControlStreamRouter`], automatically replaying
    /// any client bytes unacknowledged by the server and preparing to receive server replays.
    pub fn connect(
        &mut self,
        edge_addr: SocketAddr,
    ) -> Result<(Ipv6Addr, PlacementEpoch), ControlStreamError> {
        let mut sock = TcpStream::connect(edge_addr)?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));

        ControlFrame::Open {
            token: self.token.clone(),
            client_ack_offset: self.stream_state.recv_next_offset(),
            client_send_offset: self.stream_state.send_next_offset(),
        }
        .write_to(&mut sock)?;

        let ack = ControlFrame::read_from(&mut sock)?;
        let (server_ack_offset, control_ipv6, epoch) = match ack {
            ControlFrame::OpenAck {
                server_ack_offset,
                control_ipv6,
                epoch,
                ..
            } => (server_ack_offset, control_ipv6, epoch),
            ControlFrame::Error { code, message } => {
                return Err(ControlStreamError::RemoteError { code, message });
            }
            _ => return Err(ControlStreamError::MalformedFrame),
        };

        // Prune acknowledged client bytes and replay exact unacknowledged suffix.
        self.stream_state.apply_peer_ack(server_ack_offset);
        let to_replay = self.stream_state.replay_from(server_ack_offset)?;
        if !to_replay.is_empty() {
            ControlFrame::Data {
                seq_offset: server_ack_offset,
                payload: to_replay,
            }
            .write_to(&mut sock)?;
        }

        self.conn = Some(sock);
        self.last_control_ipv6 = Some(control_ipv6);
        self.last_epoch = Some(epoch);
        Ok((control_ipv6, epoch))
    }

    /// Simulate an abrupt network drop (or edge restart / sandbox move cutover).
    pub fn disconnect(&mut self) {
        if let Some(s) = self.conn.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Enqueue bytes to send. If connected, transmits immediately; if disconnected, buffers
    /// in the bounded replay window so they transmit seamlessly on next [`Self::connect`].
    pub fn send_bytes(&mut self, data: &[u8]) -> Result<u64, ControlStreamError> {
        let offset = self.stream_state.enqueue_outbound(data);
        if let Some(ref mut sock) = self.conn {
            ControlFrame::Data {
                seq_offset: offset,
                payload: data.to_vec(),
            }
            .write_to(sock)?;
        }
        Ok(offset)
    }

    /// Read frames until at least `target_bytes` of fresh, deduplicated server output are collected.
    pub fn recv_exact_output(
        &mut self,
        target_bytes: usize,
    ) -> Result<Vec<u8>, ControlStreamError> {
        let mut collected = Vec::with_capacity(target_bytes);
        while collected.len() < target_bytes {
            let frame = {
                let sock = self
                    .conn
                    .as_mut()
                    .ok_or_else(|| ControlStreamError::Io("not connected".into()))?;
                ControlFrame::read_from(sock)?
            };
            match frame {
                ControlFrame::Data {
                    seq_offset,
                    payload,
                } => {
                    let fresh = self.stream_state.receive_inbound(seq_offset, &payload)?;
                    collected.extend_from_slice(&fresh);
                    let ack_off = self.stream_state.recv_next_offset();
                    if let Some(ref mut sock) = self.conn {
                        ControlFrame::Ack {
                            ack_offset: ack_off,
                        }
                        .write_to(sock)?;
                    }
                }
                ControlFrame::Ack { ack_offset } => {
                    self.stream_state.apply_peer_ack(ack_offset);
                }
                ControlFrame::Error { code, message } => {
                    return Err(ControlStreamError::RemoteError { code, message });
                }
                ControlFrame::Close { .. } => break,
                _ => {}
            }
        }
        Ok(collected)
    }

    pub const fn recv_offset(&self) -> u64 {
        self.stream_state.recv_next_offset()
    }

    pub const fn send_offset(&self) -> u64 {
        self.stream_state.send_next_offset()
    }

    pub const fn last_control_ipv6(&self) -> Option<Ipv6Addr> {
        self.last_control_ipv6
    }

    pub const fn last_epoch(&self) -> Option<PlacementEpoch> {
        self.last_epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_ipv6_derivation_roundtrips() {
        let sid = JobId::new(17, 0x0102_0304_0506_0708);
        let addr = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, sid);
        assert_eq!(
            extract_sandbox_from_control_ipv6(DEFAULT_CONTROL_PREFIX_48, addr),
            Some(sid)
        );
        let wrong_prefix = [0xfd, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(extract_sandbox_from_control_ipv6(wrong_prefix, addr), None);
    }

    #[test]
    fn resumable_byte_stream_deduplicates_and_replays_exact_offsets() {
        let mut s = ResumableByteStream::new(99, 64);
        assert_eq!(s.enqueue_outbound(b"hello "), 0);
        assert_eq!(s.enqueue_outbound(b"world!"), 6);
        assert_eq!(s.replay_from(0).unwrap(), b"hello world!");
        s.apply_peer_ack(6);
        assert_eq!(s.replay_from(6).unwrap(), b"world!");
        assert!(matches!(
            s.replay_from(3),
            Err(ControlStreamError::ReplayWindowExceeded { .. })
        ));

        // Inbound partial overlap & duplicate suppression
        assert_eq!(s.receive_inbound(0, b"abcd").unwrap(), b"abcd");
        assert_eq!(s.receive_inbound(0, b"abcd").unwrap(), b""); // pure dup
        assert_eq!(s.receive_inbound(2, b"cdef").unwrap(), b"ef"); // partial overlap
        assert_eq!(s.recv_next_offset(), 6);
    }
}
