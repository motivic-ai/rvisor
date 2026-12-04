//! Unified 16-byte `RVRP` binary frame headers, primitive codecs, and stream state types.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::transport::OutBuf;

/// Connect-time handshake magic bytes carried inside `HELLO` / `HELLO(ACK)`.
pub const RVRP_MAGIC: [u8; 4] = *b"RVRP";
/// Fixed little-endian frame header length in bytes.
pub const FRAME_HEADER_LEN: usize = 16;
/// Current negotiated `RVRP` protocol version.
pub const CURRENT_PROTOCOL_VERSION: u16 = 2;
/// Minimum `RVRP` protocol version supported (v2-only pre-1.0).
pub const MIN_PROTOCOL_VERSION: u16 = 2;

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
/// Bitmask of all flags defined by protocol version 2.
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

    /// Reject any unconsumed trailing bytes for fixed-framing payloads.
    pub fn finish(&self) -> Result<(), RpcError> {
        let rem = self.remaining();
        if rem != 0 {
            return Err(RpcError::protocol(format!(
                "unexpected {rem} trailing byte(s) in wire payload"
            )));
        }
        Ok(())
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
            FRAME_HELLO => {
                if self.stream_id != 0 {
                    return Err(RpcError::protocol(format!(
                        "connection frame type {} must use stream_id=0, got {}",
                        self.frame_type, self.stream_id
                    )));
                }
                if self.payload_len as usize != HelloPayload::WIRE_LEN {
                    return Err(RpcError::protocol(format!(
                        "HELLO frame must have payload_len={}, got {}",
                        HelloPayload::WIRE_LEN,
                        self.payload_len
                    )));
                }
            }
            FRAME_PING => {
                if self.stream_id != 0 {
                    return Err(RpcError::protocol(format!(
                        "connection frame type {} must use stream_id=0, got {}",
                        self.frame_type, self.stream_id
                    )));
                }
                if self.payload_len != 0 {
                    return Err(RpcError::protocol(format!(
                        "PING frame must have payload_len=0, got {}",
                        self.payload_len
                    )));
                }
            }
            FRAME_GOAWAY => {
                if self.stream_id != 0 {
                    return Err(RpcError::protocol(format!(
                        "connection frame type {} must use stream_id=0, got {}",
                        self.frame_type, self.stream_id
                    )));
                }
            }
            FRAME_OPEN | FRAME_DATA | FRAME_END_STREAM => {
                if self.stream_id == 0 {
                    return Err(RpcError::protocol(format!(
                        "stream frame type {} must use non-zero stream_id",
                        self.frame_type
                    )));
                }
            }
            FRAME_CANCEL => {
                if self.stream_id == 0 {
                    return Err(RpcError::protocol(format!(
                        "stream frame type {} must use non-zero stream_id",
                        self.frame_type
                    )));
                }
                if self.payload_len != 0 {
                    return Err(RpcError::protocol(format!(
                        "CANCEL frame must have payload_len=0, got {}",
                        self.payload_len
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
        if bytes.len() != Self::WIRE_LEN {
            return Err(RpcError::protocol(format!(
                "HELLO payload must be exactly {} bytes, got {}",
                Self::WIRE_LEN,
                bytes.len()
            )));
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
        cur.finish()?;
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

pub(super) fn compute_deadline(d: Duration) -> (Instant, u32) {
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
