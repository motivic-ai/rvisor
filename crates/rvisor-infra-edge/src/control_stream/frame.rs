//! Control-stream addressing, HMAC authentication tokens, resumable byte-stream
//! state, and binary wire framing.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Ipv6Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};

use crate::crypto::{hmac_sha256, verify_hmac_sha256};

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
    pub tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        Self::decode_body(tag, &body)
    }

    /// Read one length-prefixed frame from a poll-timeout reader, aborting promptly when `stop`
    /// is raised or `deadline` elapses.
    pub(crate) fn read_from_with_stop<R: Read>(
        r: &mut R,
        stop: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<Self, ControlStreamError> {
        let mut hdr = [0u8; 5];
        read_exact_with_stop(r, &mut hdr, stop, deadline)?;
        let tag = hdr[0];
        let body_len = u32::from_le_bytes(hdr[1..5].try_into().unwrap()) as usize;
        if body_len > MAX_CONTROL_FRAME_PAYLOAD + 128 {
            return Err(ControlStreamError::MalformedFrame);
        }
        let mut body = vec![0u8; body_len];
        read_exact_with_stop(r, &mut body, stop, deadline)?;
        Self::decode_body(tag, &body)
    }

    fn decode_body(tag: u8, body: &[u8]) -> Result<Self, ControlStreamError> {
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

fn read_exact_with_stop<R: Read>(
    r: &mut R,
    mut buf: &mut [u8],
    stop: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<()> {
    while !buf.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "shutting down"));
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "read deadline exceeded",
            ));
        }
        match r.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
