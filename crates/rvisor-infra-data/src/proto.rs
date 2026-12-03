//! `RVDT` v2 binary wire protocol framing, codecs, and reusable zero-allocation helpers.
//!
//! Strictly implements `WIRE_PROTOCOL.md` (24-byte little-endian header, opcodes `0x0001..=0x0702`,
//! status codes `0..=21`, payload cap `16 MiB`, unknown-flag rejection, trailing-byte rejection).

use std::io::{self, ErrorKind, Read, Write};
use std::time::Duration;

use rvisor_blob::BlobId;

use crate::error::{DataError, StatusCode};

/// Binary wire protocol magic bytes (`"RVDT"`).
pub const DATA_FRAME_MAGIC: [u8; 4] = *b"RVDT";

/// Current wire protocol version.
pub const DATA_PROTO_VERSION: u16 = 2;

/// Oldest wire protocol version supported.
pub const MIN_DATA_PROTO_VERSION: u16 = 2;

/// Fixed 24-byte `RVDT` frame header size.
pub const FRAME_HEADER_LEN: usize = 24;

/// Maximum permitted wire frame payload length (16 MiB), enforced before payload allocation.
pub const MAX_DATA_FRAME_LEN: u32 = 16 * 1024 * 1024;

/// Maximum permitted single-item payload length accepted by `RingAppend`, `QueuePut`, etc.
/// Leaves enough headroom for response framing headers so every accepted item is guaranteed to
/// fit inside a single `MAX_DATA_FRAME_LEN` response frame.
pub const MAX_SINGLE_ITEM_PAYLOAD_LEN: usize = (MAX_DATA_FRAME_LEN as usize) - 64;

/// Most blob ids one `BlobRoots` response carries (33 bytes each, about 2 MiB).
pub const MAX_BLOB_ROOTS_PAGE: usize = 65_536;

/// Default cap on the ids one [`crate::DataClient::blob_roots`] walk accepts (about 550 MiB of ids).
pub const DEFAULT_MAX_BLOB_ROOTS_TOTAL: usize = 1 << 24;

/// Maximum entries returned by a single `DictScan` response (`limit == 0` uses this value; larger
/// values are clamped to it).
pub const MAX_DICT_SCAN_LIMIT: u32 = 200;

/// Maximum value preview bytes returned per entry by `DictScan` (larger values are clamped to it).
pub const MAX_DICT_SCAN_PREVIEW_BYTES: u32 = 4096;

/// Maximum number of objects returned by one `ObjectScan` page (`limit == 0` uses this value;
/// larger limits are clamped to it).
pub const MAX_OBJECT_SCAN_LIMIT: u32 = 200;

/// Maximum number of names examined during one hold of the `ObjectScan` catalog lock.
pub const MAX_OBJECT_SCAN_EXAMINED: usize = 4096;

/// Maximum messages returned by a single `QueuePeek` response (`limit == 0` uses this value; larger
/// values are clamped to it).
pub const MAX_QUEUE_PEEK_LIMIT: u32 = 200;

/// Maximum body preview bytes returned per message by `QueuePeek` (larger values are clamped to it).
pub const MAX_QUEUE_PEEK_PREVIEW_BYTES: u32 = 4096;

/// Header flag: `0` = request, `1` = response.
pub const FLAG_RESPONSE: u16 = 0x0001;
/// Header flag: `1` = wait for WAL/quorum before ack.
pub const FLAG_DURABLE: u16 = 0x0002;
/// Header flag: `1` = allow local possibly-stale read on `global` object.
pub const FLAG_STALE_OK: u16 = 0x0004;
/// Header flag: `1` = final frame for this `stream_id` (always set on unary responses).
pub const FLAG_STREAM_END: u16 = 0x0008;
/// Header flag: `1` = cancel in-flight `stream_id`.
pub const FLAG_CANCEL: u16 = 0x0010;
/// Header flag: `1` = the request runs under a job's grant; its payload ends with the
/// `grant_handle: u32` that `GrantPresent` answered on this connection.
pub const FLAG_GRANT: u16 = 0x0020;
/// Bitmask of all defined `RVDT` v2 header flags.
pub const KNOWN_FLAGS_MASK: u16 =
    FLAG_RESPONSE | FLAG_DURABLE | FLAG_STALE_OK | FLAG_STREAM_END | FLAG_CANCEL | FLAG_GRANT;
/// Byte length of the grant handle that ends the payload of a [`FLAG_GRANT`] request.
pub const GRANT_HANDLE_LEN: usize = 4;

/// `CreateOrOpenObject::obj_flags` bit 0: single-reader fast path for Queue.
pub const OBJ_FLAG_SINGLE_READER: u32 = 0x0000_0001;

/// Returns `true` if `version` is within `[MIN_DATA_PROTO_VERSION, DATA_PROTO_VERSION]`.
pub const fn is_supported_data_version(version: u16) -> bool {
    version >= MIN_DATA_PROTO_VERSION && version <= DATA_PROTO_VERSION
}

/// Negotiate the highest wire protocol version mutually supported with `[peer_min, peer_max]`.
pub const fn negotiate_data_version(peer_min: u16, peer_max: u16) -> Option<u16> {
    if peer_min > peer_max {
        return None;
    }
    let low = if peer_min > MIN_DATA_PROTO_VERSION {
        peer_min
    } else {
        MIN_DATA_PROTO_VERSION
    };
    let high = if peer_max < DATA_PROTO_VERSION {
        peer_max
    } else {
        DATA_PROTO_VERSION
    };
    if low <= high { Some(high) } else { None }
}

/// Shared object kind discriminant (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ObjectKind {
    Ring = 1,
    Queue = 2,
    Dict = 3,
    Counter = 4,
    Lock = 5,
    RLock = 6,
    RWLock = 7,
    Future = 8,
}

impl ObjectKind {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Ring),
            2 => Some(Self::Queue),
            3 => Some(Self::Dict),
            4 => Some(Self::Counter),
            5 => Some(Self::Lock),
            6 => Some(Self::RLock),
            7 => Some(Self::RWLock),
            8 => Some(Self::Future),
            _ => None,
        }
    }

    pub const fn is_lock(self) -> bool {
        matches!(self, Self::Lock | Self::RLock | Self::RWLock)
    }

    pub const fn always_durable(self) -> bool {
        matches!(self, Self::Lock | Self::RLock | Self::RWLock | Self::Future)
    }
}

/// Cross-region consistency mode (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum Consistency {
    #[default]
    Regional = 0,
    Global = 1,
}

impl Consistency {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Regional),
            1 => Some(Self::Global),
            _ => None,
        }
    }
}

/// Lock acquisition mode (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum LockMode {
    Exclusive = 1,
    Reentrant = 2,
    Shared = 3,
}

impl LockMode {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Exclusive),
            2 => Some(Self::Reentrant),
            3 => Some(Self::Shared),
            _ => None,
        }
    }
}

/// `RVDT` v2 wire operation codes (`u16`).
#[repr(u16)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Opcode {
    // Control / Session / Catalog (0x00xx)
    Hello = 0x0001,
    Ping = 0x0002,
    OpenSession = 0x0003,
    HeartbeatSession = 0x0004,
    CloseSession = 0x0005,
    CreateOrOpenObject = 0x0006,
    DeleteObject = 0x0007,
    ListObjects = 0x0008,
    CancelStream = 0x0009,
    BlobRoots = 0x000A,
    SessionOpenFenced = 0x000B,
    OpenObject = 0x000C,
    ObjectScan = 0x000D,
    GrantPresent = 0x000E,

    // Ring (0x01xx)
    RingAppend = 0x0101,
    RingFetch = 0x0102,
    RingSeek = 0x0103,
    RingStats = 0x0104,

    // Queue (0x02xx)
    QueuePut = 0x0201,
    QueueGet = 0x0202,
    QueueAck = 0x0203,
    QueueNack = 0x0204,
    QueueStats = 0x0206,
    QueuePeek = 0x0207,

    // Dict (0x03xx)
    DictGet = 0x0301,
    DictPut = 0x0302,
    DictDelete = 0x0303,
    DictCas = 0x0304,
    DictKeys = 0x0305,
    DictTx = 0x0306,
    DictLen = 0x0307,
    DictClear = 0x0308,
    DictScan = 0x0309,

    // Counter (0x04xx)
    CounterAdd = 0x0401,
    CounterGet = 0x0402,
    CounterSet = 0x0403,
    CounterCas = 0x0404,

    // Lock / RLock / RWLock (0x05xx)
    LockAcquire = 0x0501,
    LockRelease = 0x0502,
    LockRenew = 0x0503,
    LockCheck = 0x0504,

    // Future (0x06xx)
    FutureResolve = 0x0601,
    FutureAwait = 0x0602,
    FutureSubscribe = 0x0603,
    FutureAckNotification = 0x0604,

    // Replication & Cross-Region Sync (0x07xx)
    SyncDictDelta = 0x0701,
    SyncCounterDelta = 0x0702,
}

impl Opcode {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            0x0001 => Some(Self::Hello),
            0x0002 => Some(Self::Ping),
            0x0003 => Some(Self::OpenSession),
            0x0004 => Some(Self::HeartbeatSession),
            0x0005 => Some(Self::CloseSession),
            0x0006 => Some(Self::CreateOrOpenObject),
            0x0007 => Some(Self::DeleteObject),
            0x0008 => Some(Self::ListObjects),
            0x0009 => Some(Self::CancelStream),
            0x000A => Some(Self::BlobRoots),
            0x000B => Some(Self::SessionOpenFenced),
            0x000C => Some(Self::OpenObject),
            0x000D => Some(Self::ObjectScan),
            0x000E => Some(Self::GrantPresent),

            0x0101 => Some(Self::RingAppend),
            0x0102 => Some(Self::RingFetch),
            0x0103 => Some(Self::RingSeek),
            0x0104 => Some(Self::RingStats),

            0x0201 => Some(Self::QueuePut),
            0x0202 => Some(Self::QueueGet),
            0x0203 => Some(Self::QueueAck),
            0x0204 => Some(Self::QueueNack),
            0x0206 => Some(Self::QueueStats),
            0x0207 => Some(Self::QueuePeek),

            0x0301 => Some(Self::DictGet),
            0x0302 => Some(Self::DictPut),
            0x0303 => Some(Self::DictDelete),
            0x0304 => Some(Self::DictCas),
            0x0305 => Some(Self::DictKeys),
            0x0306 => Some(Self::DictTx),
            0x0307 => Some(Self::DictLen),
            0x0308 => Some(Self::DictClear),
            0x0309 => Some(Self::DictScan),

            0x0401 => Some(Self::CounterAdd),
            0x0402 => Some(Self::CounterGet),
            0x0403 => Some(Self::CounterSet),
            0x0404 => Some(Self::CounterCas),

            0x0501 => Some(Self::LockAcquire),
            0x0502 => Some(Self::LockRelease),
            0x0503 => Some(Self::LockRenew),
            0x0504 => Some(Self::LockCheck),

            0x0601 => Some(Self::FutureResolve),
            0x0602 => Some(Self::FutureAwait),
            0x0603 => Some(Self::FutureSubscribe),
            0x0604 => Some(Self::FutureAckNotification),

            0x0701 => Some(Self::SyncDictDelta),
            0x0702 => Some(Self::SyncCounterDelta),

            _ => None,
        }
    }
}

/// Raw unvalidated 24-byte `RVDT` header parsed off the wire.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RawFrameHeader {
    pub magic: [u8; 4],
    pub version: u16,
    pub flags: u16,
    pub opcode: u16,
    pub status: u16,
    pub stream_id: u64,
    pub payload_len: u32,
}

impl RawFrameHeader {
    #[inline]
    pub fn decode(bytes: &[u8; FRAME_HEADER_LEN]) -> Self {
        Self {
            magic: [bytes[0], bytes[1], bytes[2], bytes[3]],
            version: u16::from_le_bytes([bytes[4], bytes[5]]),
            flags: u16::from_le_bytes([bytes[6], bytes[7]]),
            opcode: u16::from_le_bytes([bytes[8], bytes[9]]),
            status: u16::from_le_bytes([bytes[10], bytes[11]]),
            stream_id: u64::from_le_bytes([
                bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18],
                bytes[19],
            ]),
            payload_len: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
        }
    }

    #[inline]
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&self.magic);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..10].copy_from_slice(&self.opcode.to_le_bytes());
        out[10..12].copy_from_slice(&self.status.to_le_bytes());
        out[12..20].copy_from_slice(&self.stream_id.to_le_bytes());
        out[20..24].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    /// Check stream framing invariants (`magic` and `payload_len`) BEFORE allocating any payload.
    pub fn check_framing(&self) -> Result<(), DataError> {
        if self.magic != DATA_FRAME_MAGIC {
            return Err(DataError::InvalidFrame(format!(
                "invalid magic bytes: {:?}",
                self.magic
            )));
        }
        if self.payload_len > MAX_DATA_FRAME_LEN {
            return Err(DataError::InvalidFrame(format!(
                "payload length {} exceeds max {MAX_DATA_FRAME_LEN}",
                self.payload_len
            )));
        }
        Ok(())
    }

    /// Validate semantic header fields (`version`, `flags`, `opcode`, `status`).
    pub fn validate(&self, expect_response: bool) -> Result<FrameHeader, DataError> {
        self.check_framing()?;
        if !is_supported_data_version(self.version) {
            return Err(DataError::InvalidFrame(format!(
                "unsupported protocol version {}",
                self.version
            )));
        }
        if (self.flags & !KNOWN_FLAGS_MASK) != 0 {
            return Err(DataError::InvalidFrame(format!(
                "unknown frame flags 0x{:04x}",
                self.flags & !KNOWN_FLAGS_MASK
            )));
        }
        let is_resp = (self.flags & FLAG_RESPONSE) != 0;
        if is_resp != expect_response {
            return Err(DataError::InvalidFrame(if expect_response {
                "expected response frame (FLAG_RESPONSE missing)".into()
            } else {
                "unexpected FLAG_RESPONSE on client request".into()
            }));
        }
        let status = StatusCode::from_u16(self.status).ok_or_else(|| {
            DataError::InvalidFrame(format!("unknown status code {}", self.status))
        })?;
        if !expect_response && status != StatusCode::Ok {
            return Err(DataError::InvalidFrame(format!(
                "non-zero status {} on request frame",
                self.status
            )));
        }
        let opcode = Opcode::from_u16(self.opcode).ok_or_else(|| {
            DataError::InvalidFrame(format!("unknown opcode 0x{:04x}", self.opcode))
        })?;
        if !expect_response && opcode == Opcode::GrantPresent && self.flags & FLAG_GRANT != 0 {
            return Err(DataError::InvalidFrame(
                "GrantPresent cannot carry FLAG_GRANT".into(),
            ));
        }
        Ok(FrameHeader {
            version: self.version,
            flags: self.flags,
            opcode,
            status,
            stream_id: self.stream_id,
            payload_len: self.payload_len,
        })
    }
}

/// Validated 24-byte `RVDT` frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub flags: u16,
    pub opcode: Opcode,
    pub status: StatusCode,
    pub stream_id: u64,
    pub payload_len: u32,
}

impl FrameHeader {
    #[inline]
    pub fn request(opcode: Opcode, flags: u16, stream_id: u64, payload_len: u32) -> Self {
        Self {
            version: DATA_PROTO_VERSION,
            flags: flags & !FLAG_RESPONSE,
            opcode,
            status: StatusCode::Ok,
            stream_id,
            payload_len,
        }
    }

    #[inline]
    pub fn response(opcode: Opcode, status: StatusCode, stream_id: u64, payload_len: u32) -> Self {
        Self {
            version: DATA_PROTO_VERSION,
            flags: FLAG_RESPONSE | FLAG_STREAM_END,
            opcode,
            status,
            stream_id,
            payload_len,
        }
    }

    #[inline]
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        RawFrameHeader {
            magic: DATA_FRAME_MAGIC,
            version: self.version,
            flags: self.flags,
            opcode: self.opcode as u16,
            status: self.status as u16,
            stream_id: self.stream_id,
            payload_len: self.payload_len,
        }
        .encode()
    }
}

/// Write a complete `RVDT` frame (header + payload) into `w`.
#[inline]
pub fn write_frame<W: Write>(
    w: &mut W,
    header: &FrameHeader,
    payload: &[u8],
) -> Result<(), DataError> {
    if payload.len() > MAX_DATA_FRAME_LEN as usize {
        return Err(DataError::InvalidFrame(format!(
            "outgoing payload {} exceeds max {MAX_DATA_FRAME_LEN}",
            payload.len()
        )));
    }
    let mut hdr = *header;
    hdr.payload_len = payload.len() as u32;
    w.write_all(&hdr.encode())?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    Ok(())
}

/// Write a raw error response frame (even if incoming opcode was unknown).
#[inline]
pub fn write_raw_error_frame<W: Write>(
    w: &mut W,
    raw_opcode: u16,
    stream_id: u64,
    err: &DataError,
    scratch: &mut BinWriter,
) -> Result<(), DataError> {
    scratch.clear();
    encode_error_payload(err, scratch);
    let payload = scratch.as_slice();
    let raw = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: FLAG_RESPONSE | FLAG_STREAM_END,
        opcode: raw_opcode,
        status: err.status_code() as u16,
        stream_id,
        payload_len: payload.len() as u32,
    };
    w.write_all(&raw.encode())?;
    w.write_all(payload)?;
    Ok(())
}

/// Read one raw `RVDT` frame into `payload_buf`, returning `Ok(None)` on clean EOF at frame boundary.
///
/// Enforces `magic` and `payload_len <= MAX_DATA_FRAME_LEN` BEFORE resizing `payload_buf`.
pub fn read_raw_frame<R: Read>(
    r: &mut R,
    payload_buf: &mut Vec<u8>,
) -> Result<Option<RawFrameHeader>, DataError> {
    let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
    let mut read_so_far = 0usize;
    while read_so_far < FRAME_HEADER_LEN {
        match r.read(&mut hdr_bytes[read_so_far..]) {
            Ok(0) => {
                if read_so_far == 0 {
                    return Ok(None);
                }
                return Err(DataError::InvalidFrame(format!(
                    "unexpected EOF after {read_so_far} header bytes"
                )));
            }
            Ok(n) => read_so_far += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    let raw = RawFrameHeader::decode(&hdr_bytes);
    raw.check_framing()?;
    let len = raw.payload_len as usize;
    payload_buf.clear();
    payload_buf.resize(len, 0);
    if len > 0 {
        read_exact_retry(r, payload_buf)?;
    }
    Ok(Some(raw))
}

fn read_exact_retry<R: Read>(r: &mut R, mut buf: &mut [u8]) -> Result<(), DataError> {
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => {
                return Err(DataError::InvalidFrame(
                    "unexpected EOF reading frame payload".into(),
                ));
            }
            Ok(n) => {
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(())
}

/// Reusable little-endian binary writer backed by a single `Vec<u8>`.
#[derive(Clone, Debug, Default)]
pub struct BinWriter {
    buf: Vec<u8>,
}

impl BinWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_u128(&mut self, v: u128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_raw(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_bytes(&mut self, data: &[u8]) {
        let len = u32::try_from(data.len()).expect("wire byte slice exceeds u32::MAX");
        self.write_u32(len);
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    pub fn write_opt_bytes(&mut self, data: Option<&[u8]>) {
        match data {
            None => self.write_u8(0),
            Some(b) => {
                self.write_u8(1);
                self.write_bytes(b);
            }
        }
    }

    #[inline]
    pub fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            None => self.write_u8(0),
            Some(v) => {
                self.write_u8(1);
                self.write_str(v);
            }
        }
    }

    #[inline]
    pub fn write_opt_i64(&mut self, v: Option<i64>) {
        match v {
            None => self.write_u8(0),
            Some(x) => {
                self.write_u8(1);
                self.write_i64(x);
            }
        }
    }

    #[inline]
    pub fn write_opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.write_u8(0),
            Some(x) => {
                self.write_u8(1);
                self.write_u64(x);
            }
        }
    }

    /// Patch a previously written `u32` at byte offset `pos`.
    #[inline]
    pub fn patch_u32(&mut self, pos: usize, v: u32) {
        self.buf[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
}

/// Zero-copy little-endian binary reader with strict bounds and trailing-byte validation.
#[derive(Clone, Copy, Debug)]
pub struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    #[inline]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8], DataError> {
        if self.remaining() < n {
            return Err(DataError::InvalidFrame(format!(
                "truncated payload: needed {n} bytes, {} remaining",
                self.remaining()
            )));
        }
        let start = self.pos;
        self.pos += n;
        Ok(&self.buf[start..start + n])
    }

    #[inline]
    pub fn read_u8(&mut self) -> Result<u8, DataError> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    pub fn read_bool_u8(&mut self, field: &str) -> Result<bool, DataError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DataError::InvalidFrame(format!(
                "invalid boolean byte {other} for {field}"
            ))),
        }
    }

    #[inline]
    pub fn read_u16(&mut self) -> Result<u16, DataError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    pub fn read_u32(&mut self) -> Result<u32, DataError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    pub fn read_u64(&mut self) -> Result<u64, DataError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub fn read_i64(&mut self) -> Result<i64, DataError> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub fn read_u128(&mut self) -> Result<u128, DataError> {
        let b = self.take(16)?;
        Ok(u128::from_le_bytes(b.try_into().unwrap()))
    }

    #[inline]
    pub fn read_bytes_slice(&mut self) -> Result<&'a [u8], DataError> {
        let len = self.read_u32()? as usize;
        self.take(len)
    }

    /// Read a length-prefixed byte slice and return its `(start_offset, len)` inside the backing buffer.
    #[inline]
    pub fn read_bytes_span(&mut self) -> Result<(u32, u32), DataError> {
        let len = self.read_u32()?;
        let len_usize = len as usize;
        if self.remaining() < len_usize {
            return Err(DataError::InvalidFrame(format!(
                "truncated bytes span: needed {len} bytes, {} remaining",
                self.remaining()
            )));
        }
        let start = self.pos as u32;
        self.pos += len_usize;
        Ok((start, len))
    }

    #[inline]
    pub fn read_bytes_vec(&mut self) -> Result<Vec<u8>, DataError> {
        Ok(self.read_bytes_slice()?.to_vec())
    }

    #[inline]
    pub fn read_str_slice(&mut self) -> Result<&'a str, DataError> {
        let bytes = self.read_bytes_slice()?;
        std::str::from_utf8(bytes)
            .map_err(|_| DataError::InvalidFrame("invalid UTF-8 string in wire frame".into()))
    }

    #[inline]
    pub fn read_string(&mut self) -> Result<String, DataError> {
        Ok(self.read_str_slice()?.to_owned())
    }

    #[inline]
    pub fn read_opt_bytes_slice(&mut self) -> Result<Option<&'a [u8]>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_bytes_slice()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_bytes tag {other}"
            ))),
        }
    }

    #[inline]
    pub fn read_opt_bytes(&mut self) -> Result<Option<Vec<u8>>, DataError> {
        Ok(self.read_opt_bytes_slice()?.map(<[u8]>::to_vec))
    }

    #[inline]
    pub fn read_opt_str_slice(&mut self) -> Result<Option<&'a str>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str_slice()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_str tag {other}"
            ))),
        }
    }

    #[inline]
    pub fn read_opt_i64(&mut self) -> Result<Option<i64>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_i64()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_i64 tag {other}"
            ))),
        }
    }

    #[inline]
    pub fn read_opt_u64(&mut self) -> Result<Option<u64>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_u64 tag {other}"
            ))),
        }
    }

    /// Read a collection `count: u32` and validate that `count * min_item_bytes <= remaining()`
    /// before any `Vec::with_capacity(count)` allocation.
    #[inline]
    pub fn read_checked_count(&mut self, min_item_bytes: usize) -> Result<usize, DataError> {
        let count = self.read_u32()? as usize;
        let min_total = count.checked_mul(min_item_bytes).ok_or_else(|| {
            DataError::InvalidFrame(format!("collection count {count} overflows frame bounds"))
        })?;
        if min_total > self.remaining() {
            return Err(DataError::InvalidFrame(format!(
                "collection count {count} requires at least {min_total} bytes, {} remaining",
                self.remaining()
            )));
        }
        Ok(count)
    }

    #[inline]
    pub fn read_blob_id(&mut self) -> Result<BlobId, DataError> {
        let b = self.take(BlobId::WIRE_LEN)?;
        Ok(BlobId::from_bytes(b.try_into().unwrap()))
    }

    /// Ensure all payload bytes were consumed; reject trailing bytes with [`DataError::InvalidFrame`].
    #[inline]
    pub fn finish(self) -> Result<(), DataError> {
        if self.remaining() != 0 {
            return Err(DataError::InvalidFrame(format!(
                "{} trailing bytes in frame payload",
                self.remaining()
            )));
        }
        Ok(())
    }
}

/// Encode structured error payload per `WIRE_PROTOCOL.md` Section 3.
pub fn encode_error_payload(err: &DataError, w: &mut BinWriter) {
    match err {
        DataError::RingLagged {
            requested_seq,
            earliest_seq,
            tail_seq,
            msg,
        } => {
            w.write_u64(*requested_seq);
            w.write_u64(*earliest_seq);
            w.write_u64(*tail_seq);
            w.write_str(msg);
        }
        DataError::LockContended {
            current_token,
            expires_at_ms,
            msg,
        } => {
            w.write_u64(*current_token);
            w.write_u64(*expires_at_ms);
            w.write_str(msg);
        }
        DataError::LockExpired {
            expired_at_ms,
            last_token,
            msg,
        } => {
            w.write_u64(*expired_at_ms);
            w.write_u64(*last_token);
            w.write_str(msg);
        }
        DataError::LockTaken {
            current_token,
            current_holder,
            msg,
        } => {
            w.write_u64(*current_token);
            w.write_str(current_holder);
            w.write_str(msg);
        }
        DataError::BoundViolated {
            current_value,
            min_val,
            max_val,
            msg,
        } => {
            w.write_i64(*current_value);
            w.write_opt_i64(*min_val);
            w.write_opt_i64(*max_val);
            w.write_str(msg);
        }
        DataError::NotLeader { leader_addr, msg } => {
            w.write_str(leader_addr);
            w.write_str(msg);
        }
        DataError::InvalidFrame(m)
        | DataError::InvalidArgument(m)
        | DataError::NotFound(m)
        | DataError::KindMismatch(m)
        | DataError::AlreadyExists(m)
        | DataError::LockNotHeld(m)
        | DataError::FutureAlreadyResolved(m)
        | DataError::Unauthorized(m)
        | DataError::CasMismatch(m)
        | DataError::TxConflict(m)
        | DataError::Timeout(m)
        | DataError::Cancelled(m)
        | DataError::InternalError(m)
        | DataError::Draining(m)
        | DataError::FencingTokenStale(m)
        | DataError::Io(m) => {
            w.write_str(m);
        }
    }
}

/// Decode structured error payload per `WIRE_PROTOCOL.md` Section 3.
pub fn decode_error_payload(status: StatusCode, payload: &[u8]) -> DataError {
    let mut r = BinReader::new(payload);
    let res: Result<DataError, DataError> = (|| {
        let err = match status {
            StatusCode::Ok => {
                return Err(DataError::InvalidFrame(
                    "attempted to decode error payload for StatusCode::Ok".into(),
                ));
            }
            StatusCode::InvalidFrame => DataError::InvalidFrame(r.read_string()?),
            StatusCode::InvalidArgument => DataError::InvalidArgument(r.read_string()?),
            StatusCode::NotFound => DataError::NotFound(r.read_string()?),
            StatusCode::KindMismatch => DataError::KindMismatch(r.read_string()?),
            StatusCode::AlreadyExists => DataError::AlreadyExists(r.read_string()?),
            StatusCode::RingLagged => {
                let requested_seq = r.read_u64()?;
                let earliest_seq = r.read_u64()?;
                let tail_seq = r.read_u64()?;
                let msg = r.read_string()?;
                DataError::RingLagged {
                    requested_seq,
                    earliest_seq,
                    tail_seq,
                    msg,
                }
            }
            StatusCode::LockContended => {
                let current_token = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let msg = r.read_string()?;
                DataError::LockContended {
                    current_token,
                    expires_at_ms,
                    msg,
                }
            }
            StatusCode::LockExpired => {
                let expired_at_ms = r.read_u64()?;
                let last_token = r.read_u64()?;
                let msg = r.read_string()?;
                DataError::LockExpired {
                    expired_at_ms,
                    last_token,
                    msg,
                }
            }
            StatusCode::LockTaken => {
                let current_token = r.read_u64()?;
                let current_holder = r.read_string()?;
                let msg = r.read_string()?;
                DataError::LockTaken {
                    current_token,
                    current_holder,
                    msg,
                }
            }
            StatusCode::LockNotHeld => DataError::LockNotHeld(r.read_string()?),
            StatusCode::FutureAlreadyResolved => DataError::FutureAlreadyResolved(r.read_string()?),
            StatusCode::Unauthorized => DataError::Unauthorized(r.read_string()?),
            StatusCode::CasMismatch => DataError::CasMismatch(r.read_string()?),
            StatusCode::BoundViolated => {
                let current_value = r.read_i64()?;
                let min_val = r.read_opt_i64()?;
                let max_val = r.read_opt_i64()?;
                let msg = r.read_string()?;
                DataError::BoundViolated {
                    current_value,
                    min_val,
                    max_val,
                    msg,
                }
            }
            StatusCode::TxConflict => DataError::TxConflict(r.read_string()?),
            StatusCode::Timeout => DataError::Timeout(r.read_string()?),
            StatusCode::Cancelled => DataError::Cancelled(r.read_string()?),
            StatusCode::NotLeader => {
                let leader_addr = r.read_string()?;
                let msg = r.read_string()?;
                DataError::NotLeader { leader_addr, msg }
            }
            StatusCode::InternalError => DataError::InternalError(r.read_string()?),
            StatusCode::Draining => DataError::Draining(r.read_string()?),
            StatusCode::FencingTokenStale => DataError::FencingTokenStale(r.read_string()?),
        };
        r.finish()?;
        Ok(err)
    })();
    match res {
        Ok(e) => e,
        Err(decode_err) => decode_err,
    }
}

// ---------------------------------------------------------------------------
// Wire Request & Response Structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelloReq {
    pub min_ver: u16,
    pub max_ver: u16,
    pub client_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelloResp {
    pub negotiated_ver: u16,
    pub region_id: u32,
    pub region_name: String,
    pub server_id: u64,
    pub max_frame_bytes: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateOrOpenReq {
    pub kind: ObjectKind,
    pub namespace: String,
    pub name: String,
    pub session_id: u64,
    pub consistency: Consistency,
    pub durable_default: bool,
    pub capacity: u64,
    pub max_bytes: u64,
    pub ttl_ms: u64,
    pub obj_flags: u32,
    pub min_val: Option<i64>,
    pub max_val: Option<i64>,
    pub home_region: String,
}

impl CreateOrOpenReq {
    pub fn named(kind: ObjectKind, namespace: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind,
            namespace: namespace.into(),
            name: name.into(),
            session_id: 0,
            consistency: Consistency::Regional,
            durable_default: false,
            capacity: 0,
            max_bytes: 0,
            ttl_ms: 0,
            obj_flags: 0,
            min_val: None,
            max_val: None,
            home_region: String::new(),
        }
    }

    pub fn ephemeral(kind: ObjectKind, namespace: impl Into<String>, session_id: u64) -> Self {
        Self {
            kind,
            namespace: namespace.into(),
            name: String::new(),
            session_id,
            consistency: Consistency::Regional,
            durable_default: false,
            capacity: 0,
            max_bytes: 0,
            ttl_ms: 0,
            obj_flags: 0,
            min_val: None,
            max_val: None,
            home_region: String::new(),
        }
    }

    pub fn encoded_len(&self) -> usize {
        53usize
            .saturating_add(self.namespace.len())
            .saturating_add(self.name.len())
            .saturating_add(self.home_region.len())
            .saturating_add(if self.min_val.is_some() { 8 } else { 0 })
            .saturating_add(if self.max_val.is_some() { 8 } else { 0 })
    }

    pub fn encode(&self, w: &mut BinWriter) {
        w.write_u8(self.kind as u8);
        w.write_str(&self.namespace);
        w.write_str(&self.name);
        w.write_u64(self.session_id);
        w.write_u8(self.consistency as u8);
        w.write_u8(u8::from(self.durable_default));
        w.write_u64(self.capacity);
        w.write_u64(self.max_bytes);
        w.write_u64(self.ttl_ms);
        w.write_u32(self.obj_flags);
        w.write_opt_i64(self.min_val);
        w.write_opt_i64(self.max_val);
        w.write_str(&self.home_region);
    }

    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let kind_raw = r.read_u8()?;
        let kind = ObjectKind::from_u8(kind_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown object kind {kind_raw}")))?;
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let session_id = r.read_u64()?;
        let cons_raw = r.read_u8()?;
        let consistency = Consistency::from_u8(cons_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown consistency {cons_raw}")))?;
        let durable_default = r.read_bool_u8("durable_default")?;
        let capacity = r.read_u64()?;
        let max_bytes = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        let obj_flags = r.read_u32()?;
        let min_val = r.read_opt_i64()?;
        let max_val = r.read_opt_i64()?;
        let home_region = r.read_string()?;
        Ok(Self {
            kind,
            namespace,
            name,
            session_id,
            consistency,
            durable_default,
            capacity,
            max_bytes,
            ttl_ms,
            obj_flags,
            min_val,
            max_val,
            home_region,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateOrOpenResp {
    pub object_id: u64,
    pub created: bool,
    pub kind: ObjectKind,
    pub consistency: Consistency,
    pub read_token: u128,
    pub write_token: u128,
}

impl CreateOrOpenResp {
    pub fn encode(&self, w: &mut BinWriter) {
        w.write_u64(self.object_id);
        w.write_u8(u8::from(self.created));
        w.write_u8(self.kind as u8);
        w.write_u8(self.consistency as u8);
        w.write_u128(self.read_token);
        w.write_u128(self.write_token);
    }

    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let object_id = r.read_u64()?;
        let created = r.read_bool_u8("created")?;
        let kind_raw = r.read_u8()?;
        let kind = ObjectKind::from_u8(kind_raw)
            .ok_or_else(|| DataError::InvalidFrame(format!("unknown object kind {kind_raw}")))?;
        let cons_raw = r.read_u8()?;
        let consistency = Consistency::from_u8(cons_raw)
            .ok_or_else(|| DataError::InvalidFrame(format!("unknown consistency {cons_raw}")))?;
        let read_token = r.read_u128()?;
        let write_token = r.read_u128()?;
        Ok(Self {
            object_id,
            created,
            kind,
            consistency,
            read_token,
            write_token,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectSummary {
    pub object_id: u64,
    pub kind: ObjectKind,
    pub ephemeral: bool,
    pub consistency: Consistency,
    pub namespace: String,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectScanEntry {
    pub object_id: u64,
    pub kind: ObjectKind,
    pub consistency: Consistency,
    pub name: String,
    pub count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectScanResp {
    pub done: bool,
    pub cursor: String,
    pub entries: Vec<ObjectScanEntry>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingAppendResp {
    pub first_seq: u64,
    pub last_seq: u64,
    pub tail_seq: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingFetchItem {
    pub seq: u64,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingFetchResp {
    pub next_seq: u64,
    pub tail_seq: u64,
    pub items: Vec<RingFetchItem>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingSeekResp {
    pub new_cursor: u64,
    pub earliest_seq: u64,
    pub tail_seq: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingStatsResp {
    pub earliest_seq: u64,
    pub tail_seq: u64,
    pub len: u64,
    pub total_bytes: u64,
    pub capacity: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueuePutResp {
    pub first_seq: u64,
    pub last_seq: u64,
    pub backlog: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueDelivery {
    pub delivery_id: u64,
    pub seq: u64,
    pub attempts: u32,
    pub payload: Vec<u8>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueueStatsResp {
    pub queued: u64,
    pub in_flight: u64,
    pub total_enqueued: u64,
    pub total_acked: u64,
    pub total_redelivered: u64,
    pub single_reader: bool,
    /// How long the oldest queued message has waited; `None` when nothing is queued.
    pub oldest_queued_age: Option<Duration>,
    /// Cumulative count of messages dropped because their maximum wait ran out.
    pub total_expired: u64,
}

/// Message visibility state reported by `QueuePeek`.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum QueuePeekState {
    Waiting = 1,
    InFlight = 2,
}

impl QueuePeekState {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Waiting),
            2 => Some(Self::InFlight),
            _ => None,
        }
    }
}

/// One message entry returned by `QueuePeek`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuePeekEntry {
    pub seq: u64,
    pub state: QueuePeekState,
    pub attempts: u32,
    pub age_ms: Option<u64>,
    pub expire_at_ms: u64,
    pub visible_at_ms: u64,
    pub consumer_id: String,
    pub body_len: u64,
    pub preview: Vec<u8>,
}

/// One page returned by `QueuePeek`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuePeekResp {
    pub done: bool,
    pub queued: u64,
    pub in_flight: u64,
    pub entries: Vec<QueuePeekEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictGetItem {
    pub version: u64,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictCasResp {
    pub swapped: bool,
    pub version: u64,
    pub current: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictKeysResp {
    pub next_cursor: u64,
    pub done: bool,
    pub total_len: u64,
    pub keys: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictScanEntry {
    pub key: Vec<u8>,
    pub version: u64,
    pub value_len: u64,
    pub preview: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictScanResp {
    pub done: bool,
    pub dict_version: u64,
    pub live_len: u64,
    pub entries: Vec<DictScanEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DictTxWrite {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CounterCasResp {
    pub swapped: bool,
    pub current_value: i64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockAcquireResp {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
    pub reentrant_depth: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockRenewResp {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockCheckResp {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
    pub reentrant_depth: u32,
    pub recall_pending: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FutureAwaitResp {
    pub resolved: bool,
    pub is_error: bool,
    pub error_code: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FutureSubscribeResp {
    pub delivered: bool,
    pub delivery_id: u64,
    pub is_error: bool,
    pub error_code: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictDeltaEntry {
    pub key: Vec<u8>,
    pub deleted: bool,
    pub hlc_ms: u64,
    pub logical: u32,
    pub region_id: u32,
    pub value: Vec<u8>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CounterDeltaSlot {
    pub region_id: u32,
    pub pos: u64,
    pub neg: u64,
}

/// Helper to read a frame while ignoring spurious `WouldBlock`/`TimedOut` on idle sockets only
/// when `allow_idle_timeout` is handled by caller. Exposed here for reuse in client/server.
pub fn write_all_retry<W: Write>(w: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole frame",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rvisor_protocol::{
        DATA_GRANT_EPHEMERAL_KINDS_MASK, DATA_GRANT_KIND_RANGE, is_valid_data_object_kind,
    };

    use super::ObjectKind;

    #[test]
    fn data_grant_kind_range_matches_object_kind() {
        let all_kinds = [
            ObjectKind::Ring,
            ObjectKind::Queue,
            ObjectKind::Dict,
            ObjectKind::Counter,
            ObjectKind::Lock,
            ObjectKind::RLock,
            ObjectKind::RWLock,
            ObjectKind::Future,
        ];
        for kind in all_kinds {
            let wire = match kind {
                ObjectKind::Ring => 1,
                ObjectKind::Queue => 2,
                ObjectKind::Dict => 3,
                ObjectKind::Counter => 4,
                ObjectKind::Lock => 5,
                ObjectKind::RLock => 6,
                ObjectKind::RWLock => 7,
                ObjectKind::Future => 8,
            };
            assert_eq!(kind as u8, wire);
            assert!(DATA_GRANT_KIND_RANGE.contains(&wire));
        }

        for raw in 0u8..=u8::MAX {
            let in_proto = ObjectKind::from_u8(raw).is_some();
            assert_eq!(
                DATA_GRANT_KIND_RANGE.contains(&raw),
                in_proto,
                "DATA_GRANT_KIND_RANGE out of sync with ObjectKind for wire value {raw}"
            );
            assert_eq!(
                is_valid_data_object_kind(raw),
                in_proto,
                "is_valid_data_object_kind out of sync with ObjectKind for wire value {raw}"
            );
            if raw < 16 {
                let in_mask = (DATA_GRANT_EPHEMERAL_KINDS_MASK & (1u16 << raw)) != 0;
                assert_eq!(
                    in_mask, in_proto,
                    "DATA_GRANT_EPHEMERAL_KINDS_MASK out of sync with ObjectKind for wire value {raw}"
                );
            }
        }
    }
}
