//! Unified 16-byte `RVRP` binary wire framing, primitive codecs, `mio` + `rustls` TLS 1.3
//! transport, and multiplexed client connection engine.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream as StdUnixStream;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::net::TcpStream as MioTcpStream;
#[cfg(unix)]
use mio::net::UnixStream as MioUnixStream;
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

/// Connect-time handshake magic bytes carried inside `HELLO` / `HELLO(ACK)`.
pub const RVRP_MAGIC: [u8; 4] = *b"RVRP";
/// Fixed little-endian frame header length in bytes.
pub const FRAME_HEADER_LEN: usize = 16;
/// Current negotiated `RVRP` protocol version.
pub const CURRENT_PROTOCOL_VERSION: u16 = 2;
/// Oldest `RVRP` protocol version supported (`N - 1` rule).
pub const MIN_PROTOCOL_VERSION: u16 = 1;

/// Absolute hard cap on any single frame payload (16 MiB), matching `rvisor-protocol`
/// and `RVDT` so untrusted decoders never allocate unbounded memory.
pub const MAX_HARD_FRAME_PAYLOAD: u32 = 16 * 1024 * 1024;
/// Default negotiated per-message size limit (1 MiB; services like data may negotiate up to 16 MiB).
pub const DEFAULT_MAX_MSG_BYTES: u32 = 1024 * 1024;
/// Default per-stream credit window (64 KiB).
pub const DEFAULT_STREAM_WINDOW: u32 = 64 * 1024;
/// Default connection-wide credit window (4 MiB).
pub const DEFAULT_CONN_WINDOW: u32 = 4 * 1024 * 1024;

/// Maximum metadata entries accepted in a single `OPEN` frame (guards decoder allocation).
pub const MAX_OPEN_METADATA_ENTRIES: usize = 128;

// Service method ID namespaces (shared 16-bit `FrameHeader::method_id` space)
/// First method ID reserved for `EdgeService` (`0x0001..=0x00FF`).
pub const EDGE_METHOD_MIN: u16 = 0x0001;
/// Last method ID reserved for `EdgeService`.
pub const EDGE_METHOD_MAX: u16 = 0x00FF;
/// Base method ID for `DataService` (`0x1000 | rvdt_opcode` for opcodes `0x0001..=0x0FFF`).
pub const DATA_METHOD_BASE: u16 = 0x1000;

/// Map a 12-bit `RVDT` opcode (`0x0001..=0x0FFF`) into the unified `RVRP` `method_id` space.
#[inline]
pub const fn data_method_id(rvdt_opcode: u16) -> u16 {
    DATA_METHOD_BASE | (rvdt_opcode & 0x0FFF)
}

// Frame types
pub const FRAME_HELLO: u8 = 1;
pub const FRAME_OPEN: u8 = 2;
pub const FRAME_DATA: u8 = 3;
pub const FRAME_END_STREAM: u8 = 4;
pub const FRAME_WINDOW_UPDATE: u8 = 5;
pub const FRAME_CANCEL: u8 = 6;
pub const FRAME_PING: u8 = 7;
pub const FRAME_GOAWAY: u8 = 8;

// Unified frame flags (byte 1 of `FrameHeader`)
/// Sender will send no further request/response payloads on this stream.
pub const FLAG_HALF_CLOSE: u8 = 0x01;
/// Acknowledgment bit (`HELLO(ACK)`, `PING(ACK)`).
pub const FLAG_ACK: u8 = 0x02;
/// Inline terminal stream close (`DATA | FLAG_END_STREAM` with `aux = status_code`).
pub const FLAG_END_STREAM: u8 = 0x04;
/// Request durability hint (Data service WAL/quorum flush before reply).
pub const FLAG_DURABLE: u8 = 0x08;
/// Allow stale local read on globally replicated objects (Data service).
pub const FLAG_STALE_OK: u8 = 0x10;
/// `END_STREAM` payload carries `[msg_len: u32][msg_utf8][details_len: u32][details_bytes]`.
pub const FLAG_HAS_DETAILS: u8 = 0x20;
/// `OPEN` carries zero auth/metadata header; payload is raw request body directly.
pub const FLAG_NO_META: u8 = 0x40;
/// Bitmask of all flags defined by protocol versions 1..=2.
pub const KNOWN_FLAGS_MASK: u8 = FLAG_HALF_CLOSE
    | FLAG_ACK
    | FLAG_END_STREAM
    | FLAG_DURABLE
    | FLAG_STALE_OK
    | FLAG_HAS_DETAILS
    | FLAG_NO_META;

/// Unified RPC + Data domain status codes carried in `END_STREAM` (`aux: u32`).
///
/// - `0..=17`: canonical gRPC-aligned RPC status codes (+ `Draining = 17`).
/// - `256..=266`: data-service domain status codes matching `RVDT`, paired with
///   structured binary detail payloads via [`FLAG_HAS_DETAILS`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum StatusCode {
    Ok = 0,
    Cancelled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
    Draining = 17,

    // Data-service domain status codes (RVDT convergence)
    RingLagged = 256,
    LockContended = 257,
    LockExpired = 258,
    LockTaken = 259,
    LockNotHeld = 260,
    FutureAlreadyResolved = 261,
    CasMismatch = 262,
    BoundViolated = 263,
    TxConflict = 264,
    NotLeader = 265,
    KindMismatch = 266,
}

impl StatusCode {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::Cancelled,
            3 => Self::InvalidArgument,
            4 => Self::DeadlineExceeded,
            5 => Self::NotFound,
            6 => Self::AlreadyExists,
            7 => Self::PermissionDenied,
            8 => Self::ResourceExhausted,
            9 => Self::FailedPrecondition,
            10 => Self::Aborted,
            11 => Self::OutOfRange,
            12 => Self::Unimplemented,
            13 => Self::Internal,
            14 => Self::Unavailable,
            15 => Self::DataLoss,
            16 => Self::Unauthenticated,
            17 => Self::Draining,
            256 => Self::RingLagged,
            257 => Self::LockContended,
            258 => Self::LockExpired,
            259 => Self::LockTaken,
            260 => Self::LockNotHeld,
            261 => Self::FutureAlreadyResolved,
            262 => Self::CasMismatch,
            263 => Self::BoundViolated,
            264 => Self::TxConflict,
            265 => Self::NotLeader,
            266 => Self::KindMismatch,
            _ => Self::Unknown,
        }
    }
}

/// Structured RPC error returned across all `RVRP` client and server calls.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcError {
    pub code: StatusCode,
    pub message: String,
    pub details: Vec<u8>,
}

impl RpcError {
    pub fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Vec::new(),
        }
    }

    pub fn with_details(
        code: StatusCode,
        message: impl Into<String>,
        details: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            details: details.into(),
        }
    }

    pub fn protocol(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::InvalidArgument, msg)
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// Safe little-endian binary writer shared by Edge and Data codecs.
#[derive(Clone, Debug, Default)]
pub struct WireBuf {
    buf: Vec<u8>,
}

impl WireBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    pub fn put_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn put_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub fn put_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u128(&mut self, v: u128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn put_bytes(&mut self, bytes: &[u8]) {
        self.put_u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
    }

    pub fn put_str(&mut self, s: &str) {
        self.put_bytes(s.as_bytes());
    }

    pub fn put_opt_bytes(&mut self, opt: Option<&[u8]>) {
        match opt {
            None => self.put_u8(0),
            Some(b) => {
                self.put_u8(1);
                self.put_bytes(b);
            }
        }
    }

    pub fn put_opt_i64(&mut self, opt: Option<i64>) {
        match opt {
            None => self.put_u8(0),
            Some(v) => {
                self.put_u8(1);
                self.put_i64(v);
            }
        }
    }
}

/// Safe bounds-checked little-endian wire reader shared by Edge and Data codecs.
pub struct WireCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireCursor<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub fn read_slice(&mut self, len: usize) -> Result<&'a [u8], RpcError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| RpcError::protocol("length overflow"))?;
        if end > self.buf.len() {
            return Err(RpcError::protocol(format!(
                "truncated wire message: need {len} bytes, have {}",
                self.remaining()
            )));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N], RpcError> {
        let s = self.read_slice(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(s);
        Ok(arr)
    }

    pub fn read_u8(&mut self) -> Result<u8, RpcError> {
        Ok(self.read_array::<1>()?[0])
    }

    pub fn read_bool(&mut self) -> Result<bool, RpcError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(RpcError::protocol(format!("invalid bool byte {other}"))),
        }
    }

    pub fn read_u16(&mut self) -> Result<u16, RpcError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    pub fn read_u32(&mut self) -> Result<u32, RpcError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    pub fn read_u64(&mut self) -> Result<u64, RpcError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    pub fn read_i32(&mut self) -> Result<i32, RpcError> {
        Ok(i32::from_le_bytes(self.read_array::<4>()?))
    }

    pub fn read_i64(&mut self) -> Result<i64, RpcError> {
        Ok(i64::from_le_bytes(self.read_array::<8>()?))
    }

    pub fn read_u128(&mut self) -> Result<u128, RpcError> {
        Ok(u128::from_le_bytes(self.read_array::<16>()?))
    }

    pub fn read_bytes_slice(&mut self) -> Result<&'a [u8], RpcError> {
        let len = self.read_u32()? as usize;
        self.read_slice(len)
    }

    pub fn read_bytes(&mut self) -> Result<Vec<u8>, RpcError> {
        Ok(self.read_bytes_slice()?.to_vec())
    }

    pub fn read_string(&mut self) -> Result<String, RpcError> {
        let b = self.read_bytes_slice()?;
        std::str::from_utf8(b)
            .map(ToOwned::to_owned)
            .map_err(|_| RpcError::protocol("invalid utf-8 string"))
    }

    pub fn read_opt_bytes(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_bytes()?)),
            other => Err(RpcError::protocol(format!("invalid opt_bytes tag {other}"))),
        }
    }

    pub fn read_opt_i64(&mut self) -> Result<Option<i64>, RpcError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_i64()?)),
            other => Err(RpcError::protocol(format!("invalid opt_i64 tag {other}"))),
        }
    }
}

/// Fixed 16-byte unified `RVRP` frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub frame_type: u8,
    pub flags: u8,
    pub method_id: u16,
    pub stream_id: u32,
    pub payload_len: u32,
    pub aux: u32,
}

impl FrameHeader {
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0] = self.frame_type;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.method_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.stream_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.aux.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8; FRAME_HEADER_LEN]) -> Self {
        Self {
            frame_type: b[0],
            flags: b[1],
            method_id: u16::from_le_bytes([b[2], b[3]]),
            stream_id: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            payload_len: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            aux: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        }
    }

    /// Decode a 16-byte header from an arbitrary slice.
    pub fn decode_slice(b: &[u8]) -> Result<Self, RpcError> {
        if b.len() < FRAME_HEADER_LEN {
            return Err(RpcError::protocol(format!(
                "frame header too short: {} < {FRAME_HEADER_LEN}",
                b.len()
            )));
        }
        let mut arr = [0u8; FRAME_HEADER_LEN];
        arr.copy_from_slice(&b[..FRAME_HEADER_LEN]);
        Ok(Self::decode(&arr))
    }

    /// Strict structural validation used by the frame parser and fuzz target.
    pub fn validate(&self, max_payload: usize) -> Result<(), RpcError> {
        if (self.flags & !KNOWN_FLAGS_MASK) != 0 {
            return Err(RpcError::protocol(format!(
                "unknown frame flags 0x{:02x}",
                self.flags & !KNOWN_FLAGS_MASK
            )));
        }
        let cap = max_payload.min(MAX_HARD_FRAME_PAYLOAD as usize);
        if (self.payload_len as usize) > cap {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                format!("frame payload_len {} exceeds cap {cap}", self.payload_len),
            ));
        }
        match self.frame_type {
            FRAME_HELLO | FRAME_PING | FRAME_GOAWAY => {
                if self.stream_id != 0 {
                    return Err(RpcError::protocol(format!(
                        "connection frame type {} must use stream_id=0, got {}",
                        self.frame_type, self.stream_id
                    )));
                }
            }
            FRAME_OPEN | FRAME_DATA | FRAME_END_STREAM | FRAME_CANCEL => {
                if self.stream_id == 0 {
                    return Err(RpcError::protocol(format!(
                        "stream frame type {} must use non-zero stream_id",
                        self.frame_type
                    )));
                }
            }
            FRAME_WINDOW_UPDATE => {
                if self.payload_len != 0 {
                    return Err(RpcError::protocol(
                        "WINDOW_UPDATE frame must have payload_len=0",
                    ));
                }
            }
            other => {
                return Err(RpcError::protocol(format!("unknown frame_type {other}")));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawFrame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

impl RawFrame {
    pub fn encode_into(&self, dst: &mut Vec<u8>) {
        dst.extend_from_slice(&self.header.encode());
        dst.extend_from_slice(&self.payload);
    }

    /// Try to decode one validated frame from `buf`, advancing `*pos` on success.
    /// Returns `Ok(None)` when more bytes are required.
    pub fn try_decode(
        buf: &[u8],
        pos: &mut usize,
        max_payload: usize,
    ) -> Result<Option<Self>, RpcError> {
        let avail = buf.len().saturating_sub(*pos);
        if avail < FRAME_HEADER_LEN {
            return Ok(None);
        }
        let hdr = FrameHeader::decode_slice(&buf[*pos..*pos + FRAME_HEADER_LEN])?;
        hdr.validate(max_payload)?;
        let plen = hdr.payload_len as usize;
        let frame_total = FRAME_HEADER_LEN
            .checked_add(plen)
            .ok_or_else(|| RpcError::protocol("frame length overflow"))?;
        if avail < frame_total {
            return Ok(None);
        }
        let payload = buf[*pos + FRAME_HEADER_LEN..*pos + frame_total].to_vec();
        *pos += frame_total;
        Ok(Some(Self {
            header: hdr,
            payload,
        }))
    }
}

/// Connect-time handshake parameters carried in `HELLO` / `HELLO(ACK)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HelloPayload {
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
}

impl HelloPayload {
    pub const WIRE_LEN: usize = 20;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::WIRE_LEN);
        out.extend_from_slice(&RVRP_MAGIC);
        out.extend_from_slice(&self.min_version.to_le_bytes());
        out.extend_from_slice(&self.max_version.to_le_bytes());
        out.extend_from_slice(&self.max_message_bytes.to_le_bytes());
        out.extend_from_slice(&self.initial_stream_window.to_le_bytes());
        out.extend_from_slice(&self.initial_conn_window.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, RpcError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(RpcError::protocol("HELLO payload too short"));
        }
        if bytes[0..4] != RVRP_MAGIC {
            return Err(RpcError::protocol("invalid RVRP magic in HELLO"));
        }
        let min_version = u16::from_le_bytes([bytes[4], bytes[5]]);
        let max_version = u16::from_le_bytes([bytes[6], bytes[7]]);
        if min_version == 0 || min_version > max_version {
            return Err(RpcError::protocol(format!(
                "invalid HELLO version range {min_version}..={max_version}"
            )));
        }
        let max_message_bytes = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let initial_stream_window =
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let initial_conn_window = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        if max_message_bytes == 0 || max_message_bytes > MAX_HARD_FRAME_PAYLOAD {
            return Err(RpcError::protocol(format!(
                "invalid HELLO max_message_bytes {max_message_bytes}"
            )));
        }
        if initial_stream_window == 0 || initial_conn_window == 0 {
            return Err(RpcError::protocol(
                "HELLO initial flow-control windows must be non-zero",
            ));
        }
        Ok(Self {
            min_version,
            max_version,
            max_message_bytes,
            initial_stream_window,
            initial_conn_window,
        })
    }
}

/// Encode `END_STREAM` payload (`FLAG_HAS_DETAILS` set iff `!details.is_empty()`).
pub fn encode_end_stream_payload(message: &str, details: &[u8]) -> (u8, Vec<u8>) {
    if details.is_empty() {
        (0, message.as_bytes().to_vec())
    } else {
        let mut wb = WireBuf::with_capacity(8 + message.len() + details.len());
        wb.put_str(message);
        wb.put_bytes(details);
        (FLAG_HAS_DETAILS, wb.into_vec())
    }
}

/// Decode `END_STREAM` payload into `(message, details)`.
pub fn decode_end_stream_payload(flags: u8, payload: &[u8]) -> Result<(String, Vec<u8>), RpcError> {
    if (flags & FLAG_HAS_DETAILS) != 0 {
        let mut cur = WireCursor::new(payload);
        let msg = cur.read_string()?;
        let details = cur.read_bytes()?;
        Ok((msg, details))
    } else {
        Ok((String::from_utf8_lossy(payload).into_owned(), Vec::new()))
    }
}

/// Per-call options: deadline, bearer token, key-value metadata, and data flags.
#[derive(Clone, Debug)]
pub struct CallOptions {
    pub deadline: Duration,
    pub auth_token: Option<String>,
    pub metadata: Vec<(String, String)>,
    pub durable: bool,
    pub stale_ok: bool,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(10),
            auth_token: None,
            metadata: Vec::new(),
            durable: false,
            stale_ok: false,
        }
    }
}

impl CallOptions {
    pub fn with_auth(token: impl Into<String>) -> Self {
        Self {
            auth_token: Some(token.into()),
            ..Self::default()
        }
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn with_meta(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.metadata.push((key.into(), val.into()));
        self
    }

    pub fn with_durable(mut self, durable: bool) -> Self {
        self.durable = durable;
        self
    }

    pub fn with_stale_ok(mut self, stale_ok: bool) -> Self {
        self.stale_ok = stale_ok;
        self
    }

    #[inline]
    pub fn is_meta_empty(&self) -> bool {
        self.auth_token.is_none() && self.metadata.is_empty()
    }

    #[inline]
    pub fn extra_flags(&self) -> u8 {
        let mut f = 0u8;
        if self.durable {
            f |= FLAG_DURABLE;
        }
        if self.stale_ok {
            f |= FLAG_STALE_OK;
        }
        f
    }
}

/// Metadata decoded from an `OPEN` frame header.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OpenMeta {
    pub auth_token: Option<String>,
    pub metadata: Vec<(String, String)>,
    pub inline_body: Option<Vec<u8>>,
}

pub fn encode_open_payload(
    opts: &CallOptions,
    inline_body: Option<&[u8]>,
) -> Result<Vec<u8>, RpcError> {
    let auth_bytes = opts.auth_token.as_deref().unwrap_or("").as_bytes();
    let auth_len = u16::try_from(auth_bytes.len()).map_err(|_| {
        RpcError::new(
            StatusCode::InvalidArgument,
            format!("auth_token length {} exceeds u16::MAX", auth_bytes.len()),
        )
    })?;
    if opts.metadata.len() > MAX_OPEN_METADATA_ENTRIES {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            format!(
                "metadata entry count {} exceeds max {MAX_OPEN_METADATA_ENTRIES}",
                opts.metadata.len()
            ),
        ));
    }
    let meta_count = opts.metadata.len() as u16;
    let mut out = Vec::with_capacity(
        4 + auth_bytes.len() + inline_body.map_or(0, |b| b.len()) + opts.metadata.len() * 24,
    );
    out.extend_from_slice(&auth_len.to_le_bytes());
    out.extend_from_slice(auth_bytes);
    out.extend_from_slice(&meta_count.to_le_bytes());
    for (k, v) in &opts.metadata {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        let klen = u16::try_from(kb.len()).map_err(|_| {
            RpcError::new(
                StatusCode::InvalidArgument,
                format!("metadata key length {} exceeds u16::MAX", kb.len()),
            )
        })?;
        let vlen = u16::try_from(vb.len()).map_err(|_| {
            RpcError::new(
                StatusCode::InvalidArgument,
                format!("metadata value length {} exceeds u16::MAX", vb.len()),
            )
        })?;
        out.extend_from_slice(&klen.to_le_bytes());
        out.extend_from_slice(kb);
        out.extend_from_slice(&vlen.to_le_bytes());
        out.extend_from_slice(vb);
    }
    if let Some(body) = inline_body {
        out.extend_from_slice(body);
    }
    Ok(out)
}

pub fn decode_open_payload(bytes: &[u8]) -> Result<OpenMeta, RpcError> {
    let mut cur = WireCursor::new(bytes);
    let auth_len = cur.read_u16()? as usize;
    let auth_slice = cur.read_slice(auth_len)?;
    let auth_token = if auth_len == 0 {
        None
    } else {
        Some(
            std::str::from_utf8(auth_slice)
                .map(ToOwned::to_owned)
                .map_err(|_| RpcError::protocol("invalid utf-8 auth token"))?,
        )
    };
    let meta_count = cur.read_u16()? as usize;
    if meta_count > MAX_OPEN_METADATA_ENTRIES {
        return Err(RpcError::protocol(format!(
            "OPEN metadata count {meta_count} exceeds max {MAX_OPEN_METADATA_ENTRIES}"
        )));
    }
    let mut metadata = Vec::with_capacity(meta_count.min(16));
    for _ in 0..meta_count {
        let klen = cur.read_u16()? as usize;
        let k = std::str::from_utf8(cur.read_slice(klen)?)
            .map(ToOwned::to_owned)
            .map_err(|_| RpcError::protocol("invalid utf-8 metadata key"))?;
        let vlen = cur.read_u16()? as usize;
        let v = std::str::from_utf8(cur.read_slice(vlen)?)
            .map(ToOwned::to_owned)
            .map_err(|_| RpcError::protocol("invalid utf-8 metadata value"))?;
        metadata.push((k, v));
    }
    let rem = cur.remaining();
    let inline_body = if rem > 0 {
        Some(cur.read_slice(rem)?.to_vec())
    } else {
        None
    };
    Ok(OpenMeta {
        auth_token,
        metadata,
        inline_body,
    })
}

/// Decode an `OPEN` frame payload honoring [`FLAG_NO_META`] (zero-overhead raw body fast path).
pub fn decode_open_payload_with_flags(flags: u8, bytes: &[u8]) -> Result<OpenMeta, RpcError> {
    if (flags & FLAG_NO_META) != 0 {
        return Ok(OpenMeta {
            auth_token: None,
            metadata: Vec::new(),
            inline_body: if bytes.is_empty() {
                None
            } else {
                Some(bytes.to_vec())
            },
        });
    }
    decode_open_payload(bytes)
}

/// Build a `rustls::ClientConfig` trusting the provided PEM CA certificate (`ring` provider).
pub fn build_client_tls_config(ca_cert_pem: &[u8]) -> Result<Arc<ClientConfig>, RpcError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse ca cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            "no certificates found in CA PEM",
        ));
    }
    for c in certs {
        roots
            .add(c)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("add root cert: {e}")))?;
    }
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("tls versions: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Build a `rustls::ServerConfig` from PEM certificate chain & private key (`ring` provider, TLS 1.3 only).
pub fn build_server_tls_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ServerConfig>, RpcError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse server cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            "no certificates found in server PEM",
        ));
    }
    let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse server key PEM: {e}")))?;
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("tls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("server tls cert/key: {e}")))?;
    Ok(Arc::new(cfg))
}

/// Contiguous outbound byte buffer (zero `VecDeque` ring-wrap splits, single `write()` syscall
/// per frame, `memcpy` fast path on `extend_from_slice`).
#[derive(Default)]
pub struct OutBuf {
    buf: Vec<u8>,
    pos: usize,
}

impl OutBuf {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            pos: 0,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    #[inline]
    pub fn push_slice(&mut self, data: &[u8]) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn consume(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n).min(self.buf.len());
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 65536 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }
}

/// Default per-tick read cap for non-blocking `mio` loops (`256 KiB`) before framing
/// validation runs. Connections negotiating a larger `max_message_bytes` adaptively
/// raise their per-tick read budget up to `min(max_message_bytes, 4 MiB)` (or an
/// explicit config override) so multi-megabyte frames ingest in a single poll tick.
pub const MAX_READ_BYTES_PER_TICK: usize = 256 * 1024;
/// Upper bound for automatic per-tick read budget scaling (`4 MiB`).
pub const ADAPTIVE_READ_CAP_CEILING: usize = 4 * 1024 * 1024;

/// Compute the effective per-tick read budget given a configured floor and negotiated
/// `max_message_bytes`.
#[inline]
pub fn effective_read_cap_per_tick(configured_cap: usize, negotiated_max_msg: usize) -> usize {
    let base = if configured_cap == 0 {
        MAX_READ_BYTES_PER_TICK
    } else {
        configured_cap
    };
    let adaptive = negotiated_max_msg
        .saturating_add(FRAME_HEADER_LEN)
        .min(ADAPTIVE_READ_CAP_CEILING);
    base.max(adaptive)
        .min((MAX_HARD_FRAME_PAYLOAD as usize).saturating_add(FRAME_HEADER_LEN))
}

/// Non-blocking plaintext TCP, Unix domain socket, or TLS 1.3 transport driven by `mio::Poll`.
pub enum MioTransport {
    Plain(MioTcpStream),
    #[cfg(unix)]
    PlainUnix(MioUnixStream),
    TlsClient(MioTcpStream, Box<ClientConnection>),
    TlsServer(MioTcpStream, Box<ServerConnection>),
}

impl MioTransport {
    pub fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match self {
            Self::Plain(s) | Self::TlsClient(s, _) | Self::TlsServer(s, _) => {
                registry.register(s, token, interests)
            }
            #[cfg(unix)]
            Self::PlainUnix(u) => registry.register(u, token, interests),
        }
    }

    pub fn tcp_mut(&mut self) -> Option<&mut MioTcpStream> {
        match self {
            Self::Plain(s) | Self::TlsClient(s, _) | Self::TlsServer(s, _) => Some(s),
            #[cfg(unix)]
            Self::PlainUnix(_) => None,
        }
    }

    pub fn wants_write(&self, out_plain: &OutBuf) -> bool {
        match self {
            Self::Plain(_) => !out_plain.is_empty(),
            #[cfg(unix)]
            Self::PlainUnix(_) => !out_plain.is_empty(),
            Self::TlsClient(_, tls) => !out_plain.is_empty() || tls.wants_write(),
            Self::TlsServer(_, tls) => !out_plain.is_empty() || tls.wants_write(),
        }
    }

    /// Read available plaintext bytes into `dst` (bounded per tick). Returns `Ok(true)` on clean EOF.
    pub fn drive_read(&mut self, dst: &mut Vec<u8>) -> io::Result<bool> {
        self.drive_read_bounded(dst, MAX_READ_BYTES_PER_TICK)
            .map(|(eof, _)| eof)
    }

    /// Read up to `max_bytes` plaintext bytes into `dst`.
    /// Returns `Ok((eof, hit_cap))`: when `hit_cap` is `true`, the caller should re-poll
    /// immediately (zero timeout) after parsing frames so edge-triggered readers do not stall.
    pub fn drive_read_bounded(
        &mut self,
        dst: &mut Vec<u8>,
        max_bytes: usize,
    ) -> io::Result<(bool, bool)> {
        let cap = max_bytes.max(1);
        let mut scratch = [0u8; 65536];
        match self {
            Self::Plain(tcp) => drive_plain_read(tcp, dst, cap, &mut scratch),
            #[cfg(unix)]
            Self::PlainUnix(unix) => drive_plain_read(unix, dst, cap, &mut scratch),
            Self::TlsClient(tcp, tls) => drive_tls_read_client(tcp, tls, dst, cap),
            Self::TlsServer(tcp, tls) => drive_tls_read_server(tcp, tls, dst, cap),
        }
    }

    /// Flush queued plaintext bytes from `src` out to the underlying socket (encrypting via TLS if enabled).
    pub fn drive_write(&mut self, src: &mut OutBuf) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => drive_plain_write(tcp, src),
            #[cfg(unix)]
            Self::PlainUnix(unix) => drive_plain_write(unix, src),
            Self::TlsClient(tcp, tls) => loop {
                let mut fed_any = false;
                while !src.is_empty() && !tls.is_handshaking() {
                    match tls.writer().write(src.as_slice()) {
                        Ok(0) => break,
                        Ok(n) => {
                            src.consume(n);
                            fed_any = true;
                        }
                        Err(e) => return Err(e),
                    }
                }
                let mut would_block = false;
                let mut wrote_any = false;
                while tls.wants_write() {
                    match tls.write_tls(tcp) {
                        Ok(0) => {
                            return Err(io::Error::new(ErrorKind::WriteZero, "tls write zero"));
                        }
                        Ok(_) => wrote_any = true,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            would_block = true;
                            break;
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                if would_block || src.is_empty() || tls.is_handshaking() || (!fed_any && !wrote_any)
                {
                    break Ok(());
                }
            },
            Self::TlsServer(tcp, tls) => loop {
                let mut fed_any = false;
                while !src.is_empty() && !tls.is_handshaking() {
                    match tls.writer().write(src.as_slice()) {
                        Ok(0) => break,
                        Ok(n) => {
                            src.consume(n);
                            fed_any = true;
                        }
                        Err(e) => return Err(e),
                    }
                }
                let mut would_block = false;
                let mut wrote_any = false;
                while tls.wants_write() {
                    match tls.write_tls(tcp) {
                        Ok(0) => {
                            return Err(io::Error::new(ErrorKind::WriteZero, "tls write zero"));
                        }
                        Ok(_) => wrote_any = true,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            would_block = true;
                            break;
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                if would_block || src.is_empty() || tls.is_handshaking() || (!fed_any && !wrote_any)
                {
                    break Ok(());
                }
            },
        }
    }
}

fn drive_plain_read<R: Read>(
    stream: &mut R,
    dst: &mut Vec<u8>,
    cap: usize,
    scratch: &mut [u8],
) -> io::Result<(bool, bool)> {
    let mut total = 0usize;
    while total < cap {
        let want = (cap - total).min(scratch.len());
        match stream.read(&mut scratch[..want]) {
            Ok(0) => return Ok((true, false)),
            Ok(n) => {
                dst.extend_from_slice(&scratch[..n]);
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok((false, false)),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((false, true))
}

pub(crate) fn drive_plain_write<W: Write>(stream: &mut W, src: &mut OutBuf) -> io::Result<()> {
    while !src.is_empty() {
        match stream.write(src.as_slice()) {
            Ok(0) => {
                return Err(io::Error::new(ErrorKind::WriteZero, "socket write zero"));
            }
            Ok(n) => {
                src.consume(n);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn drive_tls_read_client(
    tcp: &mut MioTcpStream,
    tls: &mut ClientConnection,
    dst: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<(bool, bool)> {
    let mut eof = false;
    let mut total = 0usize;
    let mut scratch = [0u8; 65536];
    while total < max_bytes {
        let mut drained_any = false;
        while total < max_bytes {
            let want = (max_bytes - total).min(scratch.len());
            match tls.reader().read(&mut scratch[..want]) {
                Ok(0) => return Ok((true, false)),
                Ok(n) => {
                    dst.extend_from_slice(&scratch[..n]);
                    total += n;
                    drained_any = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok((true, false)),
                Err(e) => return Err(e),
            }
        }
        if total >= max_bytes {
            return Ok((false, true));
        }
        match tls.read_tls(tcp) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) => {
                tls.process_new_packets()
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !drained_any {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    while total < max_bytes {
        let want = (max_bytes - total).min(scratch.len());
        match tls.reader().read(&mut scratch[..want]) {
            Ok(0) => return Ok((true, false)),
            Ok(n) => {
                dst.extend_from_slice(&scratch[..n]);
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok((true, false)),
            Err(e) => return Err(e),
        }
    }
    Ok((eof, total >= max_bytes))
}

fn drive_tls_read_server(
    tcp: &mut MioTcpStream,
    tls: &mut ServerConnection,
    dst: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<(bool, bool)> {
    let mut eof = false;
    let mut total = 0usize;
    let mut scratch = [0u8; 65536];
    while total < max_bytes {
        let mut drained_any = false;
        while total < max_bytes {
            let want = (max_bytes - total).min(scratch.len());
            match tls.reader().read(&mut scratch[..want]) {
                Ok(0) => return Ok((true, false)),
                Ok(n) => {
                    dst.extend_from_slice(&scratch[..n]);
                    total += n;
                    drained_any = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok((true, false)),
                Err(e) => return Err(e),
            }
        }
        if total >= max_bytes {
            return Ok((false, true));
        }
        match tls.read_tls(tcp) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) => {
                tls.process_new_packets()
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !drained_any {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    while total < max_bytes {
        let want = (max_bytes - total).min(scratch.len());
        match tls.reader().read(&mut scratch[..want]) {
            Ok(0) => return Ok((true, false)),
            Ok(n) => {
                dst.extend_from_slice(&scratch[..n]);
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok((true, false)),
            Err(e) => return Err(e),
        }
    }
    Ok((eof, total >= max_bytes))
}

/// Items delivered to a stream's receive queue.
#[derive(Debug)]
pub enum StreamEvent {
    Data(Vec<u8>),
    DataAndEndOk(Vec<u8>),
    HalfClose,
    EndStream(StatusCode, String, Vec<u8>),
    TransportError(String),
}

/// Per-stream notification inbox so receiving frames on stream K wakes ONLY
/// stream K's waiting thread (zero thundering-herd wakeups across concurrent streams).
pub struct StreamInbox {
    pub queue: Mutex<VecDeque<StreamEvent>>,
    pub cv: Condvar,
}

impl StreamInbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::with_capacity(4)),
            cv: Condvar::new(),
        })
    }

    pub fn push(&self, ev: StreamEvent) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(ev);
        }
        self.cv.notify_one();
    }
}

pub struct StreamState {
    pub send_window: usize,
    pub recv_unacked: usize,
    pub buffered_recv_bytes: usize,
    pub recv_queue: VecDeque<StreamEvent>,
    pub inbox: Arc<StreamInbox>,
    pub recv_ended: bool,
    pub cancelled: Arc<AtomicBool>,
}

impl StreamState {
    pub fn new(initial_send_window: usize) -> Self {
        Self {
            send_window: initial_send_window,
            recv_unacked: 0,
            buffered_recv_bytes: 0,
            recv_queue: VecDeque::new(),
            inbox: StreamInbox::new(),
            recv_ended: false,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Shared client connection state between application threads and the `mio` I/O thread.
pub struct ClientShared {
    inner: Mutex<ClientInner>,
    cv: Condvar,
    waker: Waker,
    next_stream_id: AtomicU32,
    next_ping_seq: AtomicU32,
    closed: AtomicBool,
}

fn compute_deadline(d: Duration) -> (Instant, u32) {
    let now = Instant::now();
    let deadline_at = now
        .checked_add(d)
        .unwrap_or(now + Duration::from_secs(86_400 * 365));
    let deadline_ms = if d.is_zero() {
        0
    } else {
        d.as_millis().clamp(1, u32::MAX as u128) as u32
    };
    (deadline_at, deadline_ms)
}

struct ClientInner {
    outbound: OutBuf,
    streams: HashMap<u32, StreamState>,
    conn_send_window: usize,
    conn_recv_unacked: usize,
    peer_stream_window: usize,
    local_stream_window: usize,
    local_conn_window: usize,
    max_message_bytes: usize,
    enforce_client_max_send: bool,
    offered_min_version: u16,
    offered_max_version: u16,
    negotiated_version: Option<u16>,
    handshake_err: Option<RpcError>,
    goaway_last_stream_id: Option<u32>,
    pong_received: HashMap<u32, Instant>,
    transport_err: Option<String>,
}

/// Configuration for connecting an `RVRP` client.
#[derive(Clone)]
pub struct ClientConnectConfig {
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    /// When `true` (default), reject oversized outbound payloads locally before writing.
    /// Set to `false` in conformance tests to exercise server-side `max_message_bytes` enforcement.
    pub enforce_client_max_send: bool,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
    pub tls: Option<Arc<ClientConfig>>,
    pub tls_server_name: String,
    pub connect_timeout: Duration,
    /// Minimum bytes read per `mio` poll tick before yielding to frame parsing.
    /// Automatically scales up to `min(negotiated_max_message_bytes, 4 MiB)`.
    pub max_read_bytes_per_tick: usize,
}

impl Default for ClientConnectConfig {
    fn default() -> Self {
        Self {
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: DEFAULT_MAX_MSG_BYTES,
            enforce_client_max_send: true,
            initial_stream_window: DEFAULT_STREAM_WINDOW,
            initial_conn_window: DEFAULT_CONN_WINDOW,
            tls: None,
            tls_server_name: "localhost".to_owned(),
            connect_timeout: Duration::from_secs(5),
            max_read_bytes_per_tick: MAX_READ_BYTES_PER_TICK,
        }
    }
}

/// Multiplexed `RVRP` client connection supporting arbitrary concurrent streams over one TCP/TLS socket.
#[derive(Clone)]
pub struct ClientConn {
    shared: Arc<ClientShared>,
    _io_guard: Arc<IoThreadGuard>,
}

struct IoThreadGuard {
    shared: Arc<ClientShared>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for IoThreadGuard {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let _ = self.shared.waker.wake();
        if let Some(h) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl ClientConn {
    pub fn connect(addr: SocketAddr, cfg: ClientConnectConfig) -> Result<Self, RpcError> {
        let std_tcp = StdTcpStream::connect_timeout(&addr, cfg.connect_timeout)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("connect {addr}: {e}")))?;
        let _ = std_tcp.set_nodelay(true);
        std_tcp
            .set_nonblocking(true)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("set_nonblocking: {e}")))?;
        let mio_tcp = MioTcpStream::from_std(std_tcp);

        let transport = match cfg.tls.clone() {
            Some(tls_cfg) => {
                let sni = ServerName::try_from(cfg.tls_server_name.clone()).map_err(|e| {
                    RpcError::new(StatusCode::InvalidArgument, format!("invalid sni: {e}"))
                })?;
                let conn = ClientConnection::new(tls_cfg, sni).map_err(|e| {
                    RpcError::new(StatusCode::Internal, format!("tls client init: {e}"))
                })?;
                MioTransport::TlsClient(mio_tcp, Box::new(conn))
            }
            None => MioTransport::Plain(mio_tcp),
        };
        Self::connect_with_transport(transport, cfg)
    }

    /// Connect to a local `RvrpServer` over a Unix domain socket (`unix://` IPC).
    #[cfg(unix)]
    pub fn connect_unix(
        path: impl AsRef<Path>,
        cfg: ClientConnectConfig,
    ) -> Result<Self, RpcError> {
        if cfg.tls.is_some() {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "TLS over Unix domain sockets is not supported; use plaintext unix://",
            ));
        }
        let path_ref = path.as_ref();
        let std_unix = StdUnixStream::connect(path_ref).map_err(|e| {
            RpcError::new(
                StatusCode::Unavailable,
                format!("connect unix `{}`: {e}", path_ref.display()),
            )
        })?;
        std_unix
            .set_nonblocking(true)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("set_nonblocking: {e}")))?;
        let mio_unix = MioUnixStream::from_std(std_unix);
        Self::connect_with_transport(MioTransport::PlainUnix(mio_unix), cfg)
    }

    fn connect_with_transport(
        mut transport: MioTransport,
        cfg: ClientConnectConfig,
    ) -> Result<Self, RpcError> {
        let poll = Poll::new()
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio poll: {e}")))?;
        transport
            .register(
                poll.registry(),
                Token(0),
                Interest::READABLE | Interest::WRITABLE,
            )
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio register: {e}")))?;
        let waker = Waker::new(poll.registry(), Token(1))
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio waker: {e}")))?;

        let hello = HelloPayload {
            min_version: cfg.min_version,
            max_version: cfg.max_version,
            max_message_bytes: cfg.max_message_bytes,
            initial_stream_window: cfg.initial_stream_window,
            initial_conn_window: cfg.initial_conn_window,
        };
        let hello_bytes = hello.encode();
        let hello_frame = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_HELLO,
                flags: 0,
                method_id: 0,
                stream_id: 0,
                payload_len: hello_bytes.len() as u32,
                aux: 0,
            },
            payload: hello_bytes,
        };
        let mut init_out = OutBuf::with_capacity(64);
        enqueue_frame(&mut init_out, &hello_frame);

        let configured_read_cap = cfg.max_read_bytes_per_tick;
        let shared = Arc::new(ClientShared {
            inner: Mutex::new(ClientInner {
                outbound: init_out,
                streams: HashMap::new(),
                conn_send_window: cfg.initial_conn_window as usize,
                conn_recv_unacked: 0,
                peer_stream_window: cfg.initial_stream_window as usize,
                local_stream_window: cfg.initial_stream_window as usize,
                local_conn_window: cfg.initial_conn_window as usize,
                max_message_bytes: cfg.max_message_bytes as usize,
                enforce_client_max_send: cfg.enforce_client_max_send,
                offered_min_version: cfg.min_version,
                offered_max_version: cfg.max_version,
                negotiated_version: None,
                handshake_err: None,
                goaway_last_stream_id: None,
                pong_received: HashMap::new(),
                transport_err: None,
            }),
            cv: Condvar::new(),
            waker,
            next_stream_id: AtomicU32::new(1),
            next_ping_seq: AtomicU32::new(1),
            closed: AtomicBool::new(false),
        });

        let io_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rvrpc-client-io".to_owned())
            .spawn(move || run_client_io_loop(poll, transport, io_shared, configured_read_cap))
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("spawn io thread: {e}")))?;

        let guard = Arc::new(IoThreadGuard {
            shared: Arc::clone(&shared),
            handle: Mutex::new(Some(handle)),
        });

        let deadline = Instant::now() + cfg.connect_timeout;
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        while g.negotiated_version.is_none()
            && g.handshake_err.is_none()
            && g.transport_err.is_none()
        {
            let now = Instant::now();
            if now >= deadline {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "timed out waiting for RVRP HELLO(ACK)",
                ));
            }
            let (guard_res, _) = shared
                .cv
                .wait_timeout(g, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            g = guard_res;
        }
        if let Some(err) = g.handshake_err.clone() {
            return Err(err);
        }
        if let Some(ref terr) = g.transport_err {
            return Err(RpcError::new(StatusCode::Unavailable, terr.clone()));
        }
        drop(g);

        Ok(Self {
            shared,
            _io_guard: guard,
        })
    }

    pub fn negotiated_version(&self) -> u16 {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.negotiated_version.unwrap_or(0)
    }

    pub fn max_message_bytes(&self) -> usize {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.max_message_bytes
    }

    pub fn goaway_received(&self) -> Option<u32> {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.goaway_last_stream_id
    }

    pub fn is_draining(&self) -> bool {
        self.goaway_received().is_some()
    }

    /// Send a keepalive `PING` and wait for the matching `PING(ACK)`.
    pub fn ping(&self, timeout: Duration) -> Result<Duration, RpcError> {
        let seq = self.shared.next_ping_seq.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            let f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_PING,
                    flags: 0,
                    method_id: 0,
                    stream_id: 0,
                    payload_len: 0,
                    aux: seq,
                },
                payload: Vec::new(),
            };
            enqueue_frame(&mut g.outbound, &f);
        }
        let _ = self.shared.waker.wake();

        let deadline = t0 + timeout;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(at) = g.pong_received.remove(&seq) {
                return Ok(at.saturating_duration_since(t0));
            }
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "PING timed out",
                ));
            }
            let (ng, _) = self
                .shared
                .cv
                .wait_timeout(g, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }

    /// Execute a unary RPC in ONE outbound `OPEN|HALF_CLOSE` frame and receive the response.
    ///
    /// When `opts` carries no auth token and no metadata, sets [`FLAG_NO_META`] so the
    /// request payload rides directly after the 16-byte header with zero framing overhead.
    pub fn call_unary(
        &self,
        method_id: u16,
        body: &[u8],
        opts: &CallOptions,
    ) -> Result<Vec<u8>, RpcError> {
        let (deadline_at, deadline_ms) = compute_deadline(opts.deadline);
        let meta_buf;
        let (flags, payload): (u8, &[u8]) = if opts.is_meta_empty() {
            (FLAG_HALF_CLOSE | FLAG_NO_META | opts.extra_flags(), body)
        } else {
            meta_buf = encode_open_payload(opts, Some(body))?;
            (FLAG_HALF_CLOSE | opts.extra_flags(), &meta_buf)
        };
        let stream_id = self.shared.next_stream_id.fetch_add(2, Ordering::Relaxed);

        let inbox = {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.enforce_client_max_send && payload.len() > g.max_message_bytes {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    format!(
                        "request payload {} exceeds max_message_bytes {}",
                        payload.len(),
                        g.max_message_bytes
                    ),
                ));
            }
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            if let Some(last_id) = g.goaway_last_stream_id
                && stream_id > last_id
            {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "connection is draining (GOAWAY received)",
                ));
            }
            let peer_win = g.peer_stream_window;
            let st = StreamState::new(peer_win);
            let inbox = Arc::clone(&st.inbox);
            g.streams.insert(stream_id, st);
            let hdr = FrameHeader {
                frame_type: FRAME_OPEN,
                flags,
                method_id,
                stream_id,
                payload_len: payload.len() as u32,
                aux: deadline_ms,
            };
            enqueue_frame_parts(&mut g.outbound, &hdr, payload);
            inbox
        };
        let _ = self.shared.waker.wake();

        let mut stream = ClientStream {
            shared: Arc::clone(&self.shared),
            stream_id,
            inbox,
            deadline_at,
            finished: false,
        };
        let mut resp_data: Option<Vec<u8>> = None;
        loop {
            match stream.recv_next()? {
                RecvItem::Data(chunk) => match &mut resp_data {
                    Some(existing) => existing.extend_from_slice(&chunk),
                    None => resp_data = Some(chunk),
                },
                RecvItem::DataAndEndOk(chunk) => {
                    return match resp_data {
                        Some(mut existing) => {
                            existing.extend_from_slice(&chunk);
                            Ok(existing)
                        }
                        None => Ok(chunk),
                    };
                }
                RecvItem::EndOk => {
                    return Ok(resp_data.unwrap_or_default());
                }
            }
        }
    }

    /// Open a bidirectional streaming call on this connection.
    pub fn open_stream(
        &self,
        method_id: u16,
        opts: &CallOptions,
    ) -> Result<ClientStream, RpcError> {
        let (deadline_at, deadline_ms) = compute_deadline(opts.deadline);
        let (flags, payload) = if opts.is_meta_empty() {
            (FLAG_NO_META | opts.extra_flags(), Vec::new())
        } else {
            (opts.extra_flags(), encode_open_payload(opts, None)?)
        };
        let stream_id = self.shared.next_stream_id.fetch_add(2, Ordering::Relaxed);

        let inbox = {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.enforce_client_max_send && payload.len() > g.max_message_bytes {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    "OPEN metadata exceeds max_message_bytes",
                ));
            }
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            if let Some(last_id) = g.goaway_last_stream_id
                && stream_id > last_id
            {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "connection is draining (GOAWAY received)",
                ));
            }
            let peer_win = g.peer_stream_window;
            let st = StreamState::new(peer_win);
            let inbox = Arc::clone(&st.inbox);
            g.streams.insert(stream_id, st);
            let f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_OPEN,
                    flags,
                    method_id,
                    stream_id,
                    payload_len: payload.len() as u32,
                    aux: deadline_ms,
                },
                payload,
            };
            enqueue_frame(&mut g.outbound, &f);
            inbox
        };
        let _ = self.shared.waker.wake();

        Ok(ClientStream {
            shared: Arc::clone(&self.shared),
            stream_id,
            inbox,
            deadline_at,
            finished: false,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum RecvItem {
    Data(Vec<u8>),
    DataAndEndOk(Vec<u8>),
    EndOk,
}

/// Active bidirectional client stream with per-stream flow control, half-close, deadline, and cancel.
pub struct ClientStream {
    shared: Arc<ClientShared>,
    stream_id: u32,
    inbox: Arc<StreamInbox>,
    deadline_at: Instant,
    finished: bool,
}

impl ClientStream {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Send one binary message on this stream, respecting per-stream and per-connection flow control.
    pub fn send(&mut self, data: &[u8]) -> Result<(), RpcError> {
        self.send_with_flags(data, 0)
    }

    /// Half-close the client send side while keeping the receive side open.
    pub fn close_send(&mut self) -> Result<(), RpcError> {
        self.send_with_flags(&[], FLAG_HALF_CLOSE)
    }

    fn send_with_flags(&mut self, data: &[u8], flags: u8) -> Result<(), RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.enforce_client_max_send && data.len() > g.max_message_bytes {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                format!(
                    "message size {} exceeds max_message_bytes {}",
                    data.len(),
                    g.max_message_bytes
                ),
            ));
        }

        if !data.is_empty() {
            loop {
                if let Some(ref e) = g.transport_err {
                    return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
                }
                let st_win = g
                    .streams
                    .get(&self.stream_id)
                    .map(|s| s.send_window)
                    .unwrap_or(0);
                if st_win >= data.len() && g.conn_send_window >= data.len() {
                    if let Some(st) = g.streams.get_mut(&self.stream_id) {
                        st.send_window -= data.len();
                    }
                    g.conn_send_window -= data.len();
                    break;
                }
                let now = Instant::now();
                if now >= self.deadline_at {
                    send_cancel_locked(&mut g, self.stream_id, StatusCode::DeadlineExceeded);
                    g.streams.remove(&self.stream_id);
                    self.drain_unread_conn_credit(&mut g);
                    drop(g);
                    let _ = self.shared.waker.wake();
                    self.finished = true;
                    return Err(RpcError::new(
                        StatusCode::DeadlineExceeded,
                        "stream send exceeded deadline waiting for flow-control window",
                    ));
                }
                let (ng, _) = self
                    .shared
                    .cv
                    .wait_timeout(g, self.deadline_at.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
        } else if let Some(ref e) = g.transport_err {
            return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
        }

        let f = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_DATA,
                flags,
                method_id: 0,
                stream_id: self.stream_id,
                payload_len: data.len() as u32,
                aux: 0,
            },
            payload: data.to_vec(),
        };
        enqueue_frame(&mut g.outbound, &f);
        drop(g);
        let _ = self.shared.waker.wake();
        Ok(())
    }

    fn drain_unread_conn_credit(&self, g: &mut ClientInner) {
        let mut unread_bytes = 0usize;
        {
            let mut q = self.inbox.queue.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = q.pop_front() {
                if let StreamEvent::Data(b) = ev {
                    unread_bytes = unread_bytes.saturating_add(b.len());
                }
            }
        }
        if unread_bytes > 0 {
            g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(unread_bytes);
            let conn_thresh = (g.local_conn_window / 2).max(1);
            if g.conn_recv_unacked >= conn_thresh {
                let c_delta = g.conn_recv_unacked as u32;
                g.conn_recv_unacked = 0;
                enqueue_window_update(&mut g.outbound, 0, c_delta);
            }
        }
    }

    /// Explicitly cancel this stream and notify the server so it stops in-flight work.
    pub fn cancel(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        send_cancel_locked(&mut g, self.stream_id, StatusCode::Cancelled);
        g.streams.remove(&self.stream_id);
        self.drain_unread_conn_credit(&mut g);
        drop(g);
        let _ = self.shared.waker.wake();
    }

    /// Receive the next message or explicit `END_STREAM` status, replenishing flow-control credit.
    pub fn recv_next(&mut self) -> Result<RecvItem, RpcError> {
        loop {
            let ev = {
                let mut q = self.inbox.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(item) = q.pop_front() {
                        break item;
                    }
                    let now = Instant::now();
                    if now >= self.deadline_at {
                        drop(q);
                        self.finished = true;
                        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        send_cancel_locked(&mut g, self.stream_id, StatusCode::DeadlineExceeded);
                        g.streams.remove(&self.stream_id);
                        self.drain_unread_conn_credit(&mut g);
                        drop(g);
                        let _ = self.shared.waker.wake();
                        return Err(RpcError::new(
                            StatusCode::DeadlineExceeded,
                            "call deadline exceeded",
                        ));
                    }
                    let (nq, _) = self
                        .inbox
                        .cv
                        .wait_timeout(q, self.deadline_at.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    q = nq;
                }
            };

            match ev {
                StreamEvent::Data(bytes) => {
                    let len = bytes.len();
                    let mut wake = false;
                    {
                        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let st_thresh = (g.local_stream_window / 2).max(1);
                        let conn_thresh = (g.local_conn_window / 2).max(1);
                        let mut st_delta = 0u32;
                        if let Some(st) = g.streams.get_mut(&self.stream_id) {
                            st.buffered_recv_bytes = st.buffered_recv_bytes.saturating_sub(len);
                            st.recv_unacked = st.recv_unacked.saturating_add(len);
                            if st.recv_unacked >= st_thresh {
                                st_delta = st.recv_unacked as u32;
                                st.recv_unacked = 0;
                            }
                        }
                        if st_delta > 0 {
                            enqueue_window_update(&mut g.outbound, self.stream_id, st_delta);
                            wake = true;
                        }
                        g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(len);
                        if g.conn_recv_unacked >= conn_thresh {
                            let c_delta = g.conn_recv_unacked as u32;
                            g.conn_recv_unacked = 0;
                            enqueue_window_update(&mut g.outbound, 0, c_delta);
                            wake = true;
                        }
                    }
                    if wake {
                        let _ = self.shared.waker.wake();
                    }
                    return Ok(RecvItem::Data(bytes));
                }
                StreamEvent::DataAndEndOk(bytes) => {
                    self.finished = true;
                    return Ok(RecvItem::DataAndEndOk(bytes));
                }
                StreamEvent::HalfClose => continue,
                StreamEvent::EndStream(StatusCode::Ok, _, _) => {
                    self.finished = true;
                    return Ok(RecvItem::EndOk);
                }
                StreamEvent::EndStream(code, msg, details) => {
                    self.finished = true;
                    return Err(RpcError::with_details(code, msg, details));
                }
                StreamEvent::TransportError(msg) => {
                    self.finished = true;
                    return Err(RpcError::new(StatusCode::Unavailable, msg));
                }
            }
        }
    }
}

impl Drop for ClientStream {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
        }
    }
}

pub fn enqueue_frame(outbound: &mut OutBuf, f: &RawFrame) {
    enqueue_frame_parts(outbound, &f.header, &f.payload);
}

#[inline]
pub fn enqueue_frame_parts(outbound: &mut OutBuf, hdr: &FrameHeader, payload: &[u8]) {
    outbound.push_slice(&hdr.encode());
    if !payload.is_empty() {
        outbound.push_slice(payload);
    }
}

pub fn enqueue_window_update(outbound: &mut OutBuf, stream_id: u32, delta: u32) {
    let hdr = FrameHeader {
        frame_type: FRAME_WINDOW_UPDATE,
        flags: 0,
        method_id: 0,
        stream_id,
        payload_len: 0,
        aux: delta,
    };
    enqueue_frame_parts(outbound, &hdr, &[]);
}

/// Zero-thread-hop synchronous unary client speaking the exact 16-byte `RVRP` v2 wire
/// protocol against any [`crate::RvrpServer`].
///
enum SyncStream {
    Tcp(StdTcpStream),
    #[cfg(unix)]
    Unix(StdUnixStream),
}

impl SyncStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(u) => u.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(u) => u.set_write_timeout(dur),
        }
    }
}

impl Read for SyncStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.read(buf),
        }
    }
}

impl Write for SyncStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(u) => u.flush(),
        }
    }
}

/// One unary call entry for [`SyncClientConn::call_unary_batch`].
pub struct UnaryCall<'a> {
    pub method_id: u16,
    pub body: &'a [u8],
    pub opts: &'a CallOptions,
}

impl<'a> UnaryCall<'a> {
    pub fn new(method_id: u16, body: &'a [u8], opts: &'a CallOptions) -> Self {
        Self {
            method_id,
            body,
            opts,
        }
    }
}

/// Ideal for single-request-in-flight callers, pipelined batch writers, or connection pools
/// (such as `rvisor-worker-data` / `rvisor-warden-data`) that want blocking-socket latency
/// over TCP or `unix://` with zero background I/O thread wakeup overhead while staying 100%
/// wire-compatible with multiplexed [`ClientConn`] servers.
pub struct SyncClientConn {
    stream: SyncStream,
    negotiated_version: u16,
    max_message_bytes: usize,
    next_stream_id: u32,
    goaway_last_stream_id: Option<u32>,
    poisoned: bool,
    tx_buf: Vec<u8>,
    rx_buf: Vec<u8>,
    frame_buf: Vec<u8>,
}

impl SyncClientConn {
    pub fn connect(addr: SocketAddr, cfg: ClientConnectConfig) -> Result<Self, RpcError> {
        if cfg.tls.is_some() {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "SyncClientConn supports plaintext TCP/unix only; use ClientConn for TLS 1.3",
            ));
        }
        let stream = StdTcpStream::connect_timeout(&addr, cfg.connect_timeout)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("connect {addr}: {e}")))?;
        let _ = stream.set_nodelay(true);
        Self::connect_stream(SyncStream::Tcp(stream), cfg)
    }

    /// Connect to a local `RvrpServer` over a Unix domain socket (`unix://` IPC).
    #[cfg(unix)]
    pub fn connect_unix(
        path: impl AsRef<Path>,
        cfg: ClientConnectConfig,
    ) -> Result<Self, RpcError> {
        if cfg.tls.is_some() {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "SyncClientConn supports plaintext TCP/unix only; use ClientConn for TLS 1.3",
            ));
        }
        let path_ref = path.as_ref();
        let stream = StdUnixStream::connect(path_ref).map_err(|e| {
            RpcError::new(
                StatusCode::Unavailable,
                format!("connect unix `{}`: {e}", path_ref.display()),
            )
        })?;
        Self::connect_stream(SyncStream::Unix(stream), cfg)
    }

    fn connect_stream(mut stream: SyncStream, cfg: ClientConnectConfig) -> Result<Self, RpcError> {
        let _ = stream.set_read_timeout(Some(cfg.connect_timeout));
        let _ = stream.set_write_timeout(Some(cfg.connect_timeout));

        let hello = HelloPayload {
            min_version: cfg.min_version,
            max_version: cfg.max_version,
            max_message_bytes: cfg.max_message_bytes,
            initial_stream_window: cfg.initial_stream_window,
            initial_conn_window: cfg.initial_conn_window,
        };
        let hello_bytes = hello.encode();
        let hdr = FrameHeader {
            frame_type: FRAME_HELLO,
            flags: 0,
            method_id: 0,
            stream_id: 0,
            payload_len: hello_bytes.len() as u32,
            aux: 0,
        };
        let mut tx_buf = Vec::with_capacity(32768);
        tx_buf.extend_from_slice(&hdr.encode());
        tx_buf.extend_from_slice(&hello_bytes);
        stream
            .write_all(&tx_buf)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("write HELLO: {e}")))?;

        let mut rh = [0u8; FRAME_HEADER_LEN];
        stream
            .read_exact(&mut rh)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("read HELLO ACK: {e}")))?;
        let resp_hdr = FrameHeader::decode(&rh);
        resp_hdr.validate(MAX_HARD_FRAME_PAYLOAD as usize)?;
        let plen = resp_hdr.payload_len as usize;
        let mut rx_buf = Vec::with_capacity(32768);
        rx_buf.resize(plen, 0);
        if plen > 0 {
            stream.read_exact(&mut rx_buf).map_err(|e| {
                RpcError::new(StatusCode::Unavailable, format!("read HELLO body: {e}"))
            })?;
        }
        if resp_hdr.frame_type == FRAME_GOAWAY {
            let msg = String::from_utf8_lossy(&rx_buf).into_owned();
            return Err(RpcError::new(StatusCode::InvalidArgument, msg));
        }
        if resp_hdr.frame_type != FRAME_HELLO || (resp_hdr.flags & FLAG_ACK) == 0 {
            return Err(RpcError::protocol("expected HELLO(ACK)"));
        }
        let ack = HelloPayload::decode(&rx_buf)?;
        if ack.min_version != ack.max_version
            || ack.max_version < cfg.min_version
            || ack.max_version > cfg.max_version
        {
            return Err(RpcError::protocol(format!(
                "server negotiated out-of-range version {}..={} for offered {}..={}",
                ack.min_version, ack.max_version, cfg.min_version, cfg.max_version
            )));
        }

        Ok(Self {
            stream,
            negotiated_version: ack.max_version,
            max_message_bytes: (cfg.max_message_bytes.min(ack.max_message_bytes)) as usize,
            next_stream_id: 1,
            goaway_last_stream_id: None,
            poisoned: false,
            tx_buf,
            rx_buf,
            frame_buf: Vec::with_capacity(32768),
        })
    }

    pub fn negotiated_version(&self) -> u16 {
        self.negotiated_version
    }

    pub fn is_draining(&self) -> bool {
        self.goaway_last_stream_id.is_some()
    }

    /// Returns `true` if the connection has not been poisoned by a partial I/O error,
    /// timeout, or framing desynchronization and is not draining (`GOAWAY`).
    pub fn is_healthy(&self) -> bool {
        !self.poisoned && self.goaway_last_stream_id.is_none()
    }

    /// Execute one unary RPC over the 16-byte `RVRP` frame header directly on the socket,
    /// returning a borrowed slice into the connection's reusable receive buffer (zero per-call alloc).
    pub fn call_unary_slice(
        &mut self,
        method_id: u16,
        body: &[u8],
        opts: &CallOptions,
    ) -> Result<&[u8], RpcError> {
        if self.poisoned {
            return Err(RpcError::new(
                StatusCode::Unavailable,
                "SyncClientConn is poisoned after prior transport/framing error; reconnect",
            ));
        }
        let (deadline_at, deadline_ms) = compute_deadline(opts.deadline);
        if deadline_ms == 0 {
            return Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline already expired",
            ));
        }
        let stream_id = self.next_stream_id;
        if let Some(last_id) = self.goaway_last_stream_id
            && stream_id > last_id
        {
            return Err(RpcError::new(
                StatusCode::Unavailable,
                "connection is draining (GOAWAY received)",
            ));
        }
        let mut next_sid = self.next_stream_id.wrapping_add(2);
        if next_sid == 0 {
            next_sid = 1;
        }

        let meta_buf;
        let (flags, payload): (u8, &[u8]) = if opts.is_meta_empty() {
            (FLAG_HALF_CLOSE | FLAG_NO_META | opts.extra_flags(), body)
        } else {
            meta_buf = encode_open_payload(opts, Some(body))?;
            (FLAG_HALF_CLOSE | opts.extra_flags(), &meta_buf)
        };
        if payload.len() > self.max_message_bytes {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                format!(
                    "request payload {} exceeds max_message_bytes {}",
                    payload.len(),
                    self.max_message_bytes
                ),
            ));
        }

        let rem_w = deadline_at.saturating_duration_since(Instant::now());
        if rem_w.is_zero() {
            return Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline exceeded before send",
            ));
        }
        let _ = self.stream.set_write_timeout(Some(rem_w));

        let hdr = FrameHeader {
            frame_type: FRAME_OPEN,
            flags,
            method_id,
            stream_id,
            payload_len: payload.len() as u32,
            aux: deadline_ms,
        };
        self.tx_buf.clear();
        self.tx_buf.extend_from_slice(&hdr.encode());
        self.tx_buf.extend_from_slice(payload);
        self.next_stream_id = next_sid;
        if let Err(e) = self.stream.write_all(&self.tx_buf) {
            self.poisoned = true;
            return Err(
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                    RpcError::new(StatusCode::DeadlineExceeded, "write OPEN timed out")
                } else {
                    RpcError::new(StatusCode::Unavailable, format!("write OPEN: {e}"))
                },
            );
        }

        self.rx_buf.clear();
        let mut rh = [0u8; FRAME_HEADER_LEN];
        loop {
            let rem_r = deadline_at.saturating_duration_since(Instant::now());
            if rem_r.is_zero() {
                self.poisoned = true;
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "call deadline exceeded waiting for response",
                ));
            }
            let _ = self.stream.set_read_timeout(Some(rem_r));
            if let Err(e) = self.stream.read_exact(&mut rh) {
                self.poisoned = true;
                return Err(
                    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                        RpcError::new(StatusCode::DeadlineExceeded, "read frame hdr timed out")
                    } else {
                        RpcError::new(StatusCode::Unavailable, format!("read frame hdr: {e}"))
                    },
                );
            }
            let fh = FrameHeader::decode(&rh);
            if let Err(e) = fh.validate(self.max_message_bytes.saturating_add(4096)) {
                self.poisoned = true;
                return Err(e);
            }
            let plen = fh.payload_len as usize;
            self.frame_buf.resize(plen, 0);
            if plen > 0 {
                let rem_b = deadline_at.saturating_duration_since(Instant::now());
                if rem_b.is_zero() {
                    self.poisoned = true;
                    return Err(RpcError::new(
                        StatusCode::DeadlineExceeded,
                        "call deadline exceeded reading body",
                    ));
                }
                let _ = self.stream.set_read_timeout(Some(rem_b));
                if let Err(e) = self.stream.read_exact(&mut self.frame_buf) {
                    self.poisoned = true;
                    return Err(
                        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                            RpcError::new(StatusCode::DeadlineExceeded, "read body timed out")
                        } else {
                            RpcError::new(StatusCode::Unavailable, format!("read body: {e}"))
                        },
                    );
                }
            }
            match fh.frame_type {
                FRAME_DATA if fh.stream_id == stream_id => {
                    if self.rx_buf.len().saturating_add(plen) > self.max_message_bytes {
                        if (fh.flags & FLAG_END_STREAM) == 0 {
                            self.poisoned = true;
                        }
                        return Err(RpcError::new(
                            StatusCode::ResourceExhausted,
                            "accumulated unary response exceeds max_message_bytes",
                        ));
                    }
                    if self.rx_buf.is_empty() && (fh.flags & FLAG_END_STREAM) != 0 {
                        std::mem::swap(&mut self.rx_buf, &mut self.frame_buf);
                    } else if plen > 0 {
                        self.rx_buf.extend_from_slice(&self.frame_buf);
                    }
                    if (fh.flags & FLAG_END_STREAM) != 0 {
                        let code = StatusCode::from_u32(fh.aux);
                        if code == StatusCode::Ok {
                            return Ok(&self.rx_buf);
                        }
                        return Err(RpcError::new(code, "rpc failed"));
                    }
                }
                FRAME_END_STREAM if fh.stream_id == stream_id => {
                    let code = StatusCode::from_u32(fh.aux);
                    if code == StatusCode::Ok {
                        return Ok(&self.rx_buf);
                    }
                    let (msg, details) = match decode_end_stream_payload(fh.flags, &self.frame_buf)
                    {
                        Ok(v) => v,
                        Err(e) => {
                            self.poisoned = true;
                            return Err(e);
                        }
                    };
                    return Err(RpcError::with_details(code, msg, details));
                }
                FRAME_PING if (fh.flags & FLAG_ACK) == 0 => {
                    let ack = FrameHeader {
                        frame_type: FRAME_PING,
                        flags: FLAG_ACK,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: 0,
                        aux: fh.aux,
                    };
                    let _ = self.stream.write_all(&ack.encode());
                }
                FRAME_GOAWAY => {
                    self.goaway_last_stream_id = Some(fh.aux);
                    if stream_id > fh.aux {
                        return Err(RpcError::new(
                            StatusCode::Unavailable,
                            "server sent GOAWAY before accepting stream",
                        ));
                    }
                    // Otherwise keep waiting for our accepted in-flight stream to finish.
                }
                _ => continue,
            }
        }
    }

    /// Pipeline `calls` in a single outbound `write_all` syscall and collect all responses
    /// in submission order (tolerating out-of-order server completion, `PING`, and `GOAWAY`).
    ///
    /// Each call carries its own `deadline_ms` in its `OPEN.aux` frame header for server-side
    /// enforcement, while the client socket wait uses `max(deadlines)` across the batch.
    /// Any transport timeout, I/O error, or framing error poisons the connection (`is_healthy() == false`)
    /// so connection pools discard and reconnect rather than reading desynchronized bytes.
    ///
    /// Pairs with [`crate::server::RpcHandler::flush_durable_batch`] so pipelined
    /// `FLAG_DURABLE` bursts coalesce into a single server-side group-commit `fdatasync`.
    pub fn call_unary_batch(
        &mut self,
        calls: &[UnaryCall<'_>],
    ) -> Result<Vec<Result<Vec<u8>, RpcError>>, RpcError> {
        if self.poisoned {
            return Err(RpcError::new(
                StatusCode::Unavailable,
                "SyncClientConn is poisoned after prior transport/framing error; reconnect",
            ));
        }
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut overall_deadline = Instant::now();
        // Track `(index, accumulated_bytes, overflowed)` so multi-frame responses that exceed
        // `max_message_bytes` on a non-final chunk still drain cleanly through `END_STREAM`.
        let mut pending: HashMap<u32, (usize, Vec<u8>, bool)> = HashMap::with_capacity(calls.len());
        let mut results: Vec<Option<Result<Vec<u8>, RpcError>>> =
            (0..calls.len()).map(|_| None).collect();

        // Pre-validate and encode all frames into `self.tx_buf` before writing any bytes.
        self.tx_buf.clear();
        let mut next_sid = self.next_stream_id;
        for (idx, call) in calls.iter().enumerate() {
            let (deadline_at, deadline_ms) = compute_deadline(call.opts.deadline);
            if deadline_ms == 0 {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "call deadline already expired",
                ));
            }
            if deadline_at > overall_deadline {
                overall_deadline = deadline_at;
            }
            let stream_id = next_sid;
            if let Some(last_id) = self.goaway_last_stream_id
                && stream_id > last_id
            {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "connection is draining (GOAWAY received)",
                ));
            }
            next_sid = next_sid.wrapping_add(2);
            if next_sid == 0 {
                next_sid = 1;
            }

            let meta_buf;
            let (flags, payload): (u8, &[u8]) = if call.opts.is_meta_empty() {
                (
                    FLAG_HALF_CLOSE | FLAG_NO_META | call.opts.extra_flags(),
                    call.body,
                )
            } else {
                meta_buf = encode_open_payload(call.opts, Some(call.body))?;
                (FLAG_HALF_CLOSE | call.opts.extra_flags(), &meta_buf)
            };
            if payload.len() > self.max_message_bytes {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    format!(
                        "request payload {} exceeds max_message_bytes {}",
                        payload.len(),
                        self.max_message_bytes
                    ),
                ));
            }

            let hdr = FrameHeader {
                frame_type: FRAME_OPEN,
                flags,
                method_id: call.method_id,
                stream_id,
                payload_len: payload.len() as u32,
                aux: deadline_ms,
            };
            self.tx_buf.extend_from_slice(&hdr.encode());
            self.tx_buf.extend_from_slice(payload);
            pending.insert(stream_id, (idx, Vec::new(), false));
        }

        let rem_w = overall_deadline.saturating_duration_since(Instant::now());
        if rem_w.is_zero() {
            return Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "batch deadline exceeded before send",
            ));
        }
        self.next_stream_id = next_sid;
        let _ = self.stream.set_write_timeout(Some(rem_w));
        if let Err(e) = self.stream.write_all(&self.tx_buf) {
            self.poisoned = true;
            return Err(
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                    RpcError::new(StatusCode::DeadlineExceeded, "write OPEN batch timed out")
                } else {
                    RpcError::new(StatusCode::Unavailable, format!("write OPEN batch: {e}"))
                },
            );
        }

        let mut rh = [0u8; FRAME_HEADER_LEN];
        while !pending.is_empty() {
            let rem_r = overall_deadline.saturating_duration_since(Instant::now());
            if rem_r.is_zero() {
                self.poisoned = true;
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "batch deadline exceeded waiting for responses",
                ));
            }
            let _ = self.stream.set_read_timeout(Some(rem_r));
            if let Err(e) = self.stream.read_exact(&mut rh) {
                self.poisoned = true;
                return Err(
                    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                        RpcError::new(StatusCode::DeadlineExceeded, "read frame hdr timed out")
                    } else {
                        RpcError::new(StatusCode::Unavailable, format!("read frame hdr: {e}"))
                    },
                );
            }
            let fh = FrameHeader::decode(&rh);
            if let Err(e) = fh.validate(self.max_message_bytes.saturating_add(4096)) {
                self.poisoned = true;
                return Err(e);
            }
            let plen = fh.payload_len as usize;
            self.frame_buf.resize(plen, 0);
            if plen > 0 {
                let rem_b = overall_deadline.saturating_duration_since(Instant::now());
                if rem_b.is_zero() {
                    self.poisoned = true;
                    return Err(RpcError::new(
                        StatusCode::DeadlineExceeded,
                        "batch deadline exceeded reading body",
                    ));
                }
                let _ = self.stream.set_read_timeout(Some(rem_b));
                if let Err(e) = self.stream.read_exact(&mut self.frame_buf) {
                    self.poisoned = true;
                    return Err(
                        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                            RpcError::new(StatusCode::DeadlineExceeded, "read body timed out")
                        } else {
                            RpcError::new(StatusCode::Unavailable, format!("read body: {e}"))
                        },
                    );
                }
            }
            match fh.frame_type {
                FRAME_DATA => {
                    if let Some((idx, mut acc, mut overflowed)) = pending.remove(&fh.stream_id) {
                        if !overflowed {
                            if acc.len().saturating_add(plen) > self.max_message_bytes {
                                overflowed = true;
                                acc.clear();
                            } else if plen > 0 {
                                acc.extend_from_slice(&self.frame_buf);
                            }
                        }
                        if (fh.flags & FLAG_END_STREAM) != 0 {
                            if overflowed {
                                results[idx] = Some(Err(RpcError::new(
                                    StatusCode::ResourceExhausted,
                                    "accumulated unary response exceeds max_message_bytes",
                                )));
                            } else {
                                let code = StatusCode::from_u32(fh.aux);
                                if code == StatusCode::Ok {
                                    results[idx] = Some(Ok(acc));
                                } else {
                                    results[idx] = Some(Err(RpcError::new(code, "rpc failed")));
                                }
                            }
                        } else {
                            pending.insert(fh.stream_id, (idx, acc, overflowed));
                        }
                    }
                }
                FRAME_END_STREAM => {
                    if let Some((idx, acc, overflowed)) = pending.remove(&fh.stream_id) {
                        if overflowed {
                            results[idx] = Some(Err(RpcError::new(
                                StatusCode::ResourceExhausted,
                                "accumulated unary response exceeds max_message_bytes",
                            )));
                        } else {
                            let code = StatusCode::from_u32(fh.aux);
                            if code == StatusCode::Ok {
                                results[idx] = Some(Ok(acc));
                            } else {
                                let (msg, details) =
                                    match decode_end_stream_payload(fh.flags, &self.frame_buf) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            self.poisoned = true;
                                            return Err(e);
                                        }
                                    };
                                results[idx] =
                                    Some(Err(RpcError::with_details(code, msg, details)));
                            }
                        }
                    }
                }
                FRAME_PING if (fh.flags & FLAG_ACK) == 0 => {
                    let ack = FrameHeader {
                        frame_type: FRAME_PING,
                        flags: FLAG_ACK,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: 0,
                        aux: fh.aux,
                    };
                    let _ = self.stream.write_all(&ack.encode());
                }
                FRAME_GOAWAY => {
                    self.goaway_last_stream_id = Some(fh.aux);
                    let rejected: Vec<u32> = pending
                        .keys()
                        .copied()
                        .filter(|&sid| sid > fh.aux)
                        .collect();
                    for sid in rejected {
                        if let Some((idx, _, _)) = pending.remove(&sid) {
                            results[idx] = Some(Err(RpcError::new(
                                StatusCode::Unavailable,
                                "server sent GOAWAY before accepting stream",
                            )));
                        }
                    }
                }
                _ => continue,
            }
        }

        Ok(results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(RpcError::new(
                        StatusCode::Internal,
                        "missing batch response entry",
                    ))
                })
            })
            .collect())
    }
}

fn send_cancel_locked(g: &mut ClientInner, stream_id: u32, code: StatusCode) {
    let f = RawFrame {
        header: FrameHeader {
            frame_type: FRAME_CANCEL,
            flags: 0,
            method_id: 0,
            stream_id,
            payload_len: 0,
            aux: code as u32,
        },
        payload: Vec::new(),
    };
    enqueue_frame(&mut g.outbound, &f);
}

fn run_client_io_loop(
    mut poll: Poll,
    mut transport: MioTransport,
    shared: Arc<ClientShared>,
    configured_read_cap: usize,
) {
    let mut events = Events::with_capacity(64);
    let mut read_buf: Vec<u8> = Vec::with_capacity(65536);
    let mut read_pos: usize = 0;

    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = transport.drive_write(&mut g.outbound);
    }

    let mut hit_read_cap = false;
    let fail_reason: Option<String> = loop {
        if shared.closed.load(Ordering::Acquire) {
            break None;
        }
        let poll_timeout = if hit_read_cap {
            Duration::ZERO
        } else {
            Duration::from_millis(50)
        };
        if let Err(e) = poll.poll(&mut events, Some(poll_timeout)) {
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            break Some(format!("mio poll error: {e}"));
        }

        let mut readable = hit_read_cap || events.is_empty();
        let mut writable_or_woken = events.is_empty();
        for ev in events.iter() {
            if ev.token() == Token(0) {
                if ev.is_readable() {
                    readable = true;
                }
                if ev.is_writable() {
                    writable_or_woken = true;
                }
            } else {
                writable_or_woken = true;
            }
        }

        {
            let write_res = {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if writable_or_woken || transport.wants_write(&g.outbound) {
                    transport.drive_write(&mut g.outbound)
                } else {
                    Ok(())
                }
            };
            if let Err(e) = write_res {
                break Some(format!("transport write error: {e}"));
            }
        }

        hit_read_cap = false;
        if readable {
            let read_cap = {
                let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                effective_read_cap_per_tick(configured_read_cap, g.max_message_bytes)
            };
            match transport.drive_read_bounded(&mut read_buf, read_cap) {
                Ok((eof, capped)) => {
                    hit_read_cap = capped;
                    if let Err(proto_err) = parse_client_frames(&shared, &read_buf, &mut read_pos) {
                        break Some(proto_err);
                    }
                    if read_pos > 0 {
                        if read_pos == read_buf.len() {
                            read_buf.clear();
                            read_pos = 0;
                        } else if read_pos >= 32768 {
                            read_buf.drain(..read_pos);
                            read_pos = 0;
                        }
                    }
                    let write_res = {
                        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if transport.wants_write(&g.outbound) {
                            transport.drive_write(&mut g.outbound)
                        } else {
                            Ok(())
                        }
                    };
                    if let Err(e) = write_res {
                        break Some(format!("transport write error: {e}"));
                    }
                    if eof {
                        break Some("connection closed before END_STREAM".to_owned());
                    }
                }
                Err(e) => break Some(format!("transport read error: {e}")),
            }
        }
    };

    let msg = fail_reason.unwrap_or_else(|| "client connection closed".to_owned());
    let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    if g.transport_err.is_none() {
        g.transport_err = Some(msg.clone());
    }
    for st in g.streams.values_mut() {
        if !st.recv_ended {
            st.recv_ended = true;
            st.inbox.push(StreamEvent::TransportError(msg.clone()));
        }
    }
    shared.cv.notify_all();
}

fn parse_client_frames(
    shared: &Arc<ClientShared>,
    buf: &[u8],
    pos: &mut usize,
) -> Result<(), String> {
    if buf.len() - *pos < FRAME_HEADER_LEN {
        return Ok(());
    }
    let mut need_notify = false;
    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        while buf.len() - *pos >= FRAME_HEADER_LEN {
            let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
            hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
            let hdr = FrameHeader::decode(&hdr_arr);
            let max_msg = g.max_message_bytes;
            if let Err(e) = hdr.validate(max_msg.saturating_add(4096)) {
                return Err(format!("invalid frame header from server: {e}"));
            }
            let plen = hdr.payload_len as usize;
            if buf.len() - *pos < FRAME_HEADER_LEN + plen {
                break;
            }
            let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
            *pos += FRAME_HEADER_LEN + plen;

            match hdr.frame_type {
                FRAME_HELLO if (hdr.flags & FLAG_ACK) != 0 => {
                    if g.negotiated_version.is_some() {
                        return Err("duplicate HELLO(ACK) from server".to_owned());
                    }
                    match HelloPayload::decode(payload) {
                        Ok(hp) => {
                            if hp.min_version != hp.max_version
                                || hp.max_version < g.offered_min_version
                                || hp.max_version > g.offered_max_version
                            {
                                g.handshake_err = Some(RpcError::protocol(format!(
                                    "server negotiated out-of-range version {}..={} for offered {}..={}",
                                    hp.min_version,
                                    hp.max_version,
                                    g.offered_min_version,
                                    g.offered_max_version
                                )));
                            } else {
                                g.negotiated_version = Some(hp.max_version);
                                g.max_message_bytes =
                                    g.max_message_bytes.min(hp.max_message_bytes as usize);
                                g.peer_stream_window = hp.initial_stream_window as usize;
                                g.conn_send_window = hp.initial_conn_window as usize;
                            }
                            need_notify = true;
                        }
                        Err(e) => {
                            g.handshake_err = Some(e);
                            need_notify = true;
                        }
                    }
                }
                FRAME_HELLO => {
                    return Err("unexpected non-ACK HELLO frame from server".to_owned());
                }
                FRAME_DATA => {
                    if (hdr.flags & FLAG_END_STREAM) != 0 && hdr.aux == StatusCode::Ok as u32 {
                        // Single-frame unary reply (`send_unary_reply`) does not deduct
                        // connection flow-control credits, so we must not inflate
                        // `conn_recv_unacked` here.
                        if let Some(st) = g.streams.remove(&hdr.stream_id) {
                            st.inbox.push(StreamEvent::DataAndEndOk(payload.to_vec()));
                        }
                    } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                        // Push directly under `shared.inner` (strict lock order
                        // `shared.inner -> inbox.queue`, matching `drain_unread_conn_credit`
                        // and `fail_all_client_streams`) so a concurrent `ClientStream::cancel()`
                        // cannot remove the stream and drain its inbox before our `Data` lands.
                        if !payload.is_empty() {
                            st.buffered_recv_bytes += payload.len();
                            st.inbox.push(StreamEvent::Data(payload.to_vec()));
                        }
                        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
                            st.inbox.push(StreamEvent::HalfClose);
                        }
                        if (hdr.flags & FLAG_END_STREAM) != 0 {
                            let code = StatusCode::from_u32(hdr.aux);
                            if let Some(removed) = g.streams.remove(&hdr.stream_id) {
                                removed.inbox.push(StreamEvent::EndStream(
                                    code,
                                    String::new(),
                                    Vec::new(),
                                ));
                            }
                        }
                    } else if !payload.is_empty() && (hdr.flags & FLAG_END_STREAM) == 0 {
                        // Stream was already cancelled/dropped locally while DATA was in flight;
                        // return connection-level flow-control credit so sibling streams never stall.
                        g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(payload.len());
                        let conn_thresh = (g.local_conn_window / 2).max(1);
                        if g.conn_recv_unacked >= conn_thresh {
                            let c_delta = g.conn_recv_unacked as u32;
                            g.conn_recv_unacked = 0;
                            enqueue_window_update(&mut g.outbound, 0, c_delta);
                        }
                    }
                }
                FRAME_END_STREAM => {
                    let code = StatusCode::from_u32(hdr.aux);
                    let (msg, details) = decode_end_stream_payload(hdr.flags, payload)
                        .unwrap_or_else(|e| (e.message, Vec::new()));
                    if let Some(st) = g.streams.remove(&hdr.stream_id) {
                        st.inbox.push(StreamEvent::EndStream(code, msg, details));
                    }
                }
                FRAME_WINDOW_UPDATE => {
                    let delta = hdr.aux as usize;
                    if hdr.stream_id == 0 {
                        g.conn_send_window = g.conn_send_window.saturating_add(delta);
                    } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                        st.send_window = st.send_window.saturating_add(delta);
                    }
                    need_notify = true;
                }
                FRAME_PING => {
                    if (hdr.flags & FLAG_ACK) != 0 {
                        g.pong_received.insert(hdr.aux, Instant::now());
                        need_notify = true;
                    } else {
                        let ack = RawFrame {
                            header: FrameHeader {
                                frame_type: FRAME_PING,
                                flags: FLAG_ACK,
                                method_id: 0,
                                stream_id: 0,
                                payload_len: 0,
                                aux: hdr.aux,
                            },
                            payload: Vec::new(),
                        };
                        enqueue_frame(&mut g.outbound, &ack);
                    }
                }
                FRAME_GOAWAY => {
                    g.goaway_last_stream_id = Some(hdr.aux);
                    if g.negotiated_version.is_none() {
                        let msg = String::from_utf8_lossy(payload).into_owned();
                        g.handshake_err = Some(RpcError::new(
                            StatusCode::InvalidArgument,
                            if msg.is_empty() {
                                "server rejected handshake with GOAWAY".to_owned()
                            } else {
                                msg
                            },
                        ));
                    }
                    need_notify = true;
                }
                _ => {}
            }
        }
    }
    if need_notify {
        shared.cv.notify_all();
    }
    Ok(())
}
