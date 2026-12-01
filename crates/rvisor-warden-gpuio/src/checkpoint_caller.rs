#![forbid(unsafe_code)]

//! Runtime-neutral wire codec (`"RVGC"`, v1) and callee service loop for CUDA checkpointing.
//!
//! Splits CUDA checkpoint invocation into two halves across an abstract byte channel:
//! - the **callee** runs beside the target CUDA process (in a sandbox guest, microVM guest
//!   agent, or host helper) and implements [`CudaCheckpointCallee`] via [`serve`];
//! - the **orchestrator** sends encoded [`Request`] frames and validates [`Response`] frames.

use std::fmt;
use std::io::{self, Read, Write};

use crate::cuda_checkpoint::{
    CUDA_ERROR_ILLEGAL_STATE, CUDA_ERROR_INVALID_VALUE, CUDA_ERROR_OUT_OF_MEMORY,
    CUDA_ERROR_TIMEOUT, CuCheckpointState, CudaCheckpointError, LibcudaCheckpoint,
};

/// Wire magic bytes framing CUDA checkpoint caller messages (`"RVGC"`).
pub const CHECKPOINT_CALLER_MAGIC: [u8; 4] = *b"RVGC";

/// Current wire protocol version for the CUDA checkpoint caller protocol.
pub const CHECKPOINT_CALLER_VERSION: u16 = 1;

/// Fixed byte length of the common `RVGC` frame header.
pub const FRAME_HEADER_LEN: usize = 20;

/// Maximum total frame length on the wire, including the header (4 KiB).
pub const MAX_FRAME_LEN: usize = 4096;

/// Maximum payload length following the fixed 20-byte header.
pub const MAX_PAYLOAD_LEN: usize = MAX_FRAME_LEN - FRAME_HEADER_LEN;

/// Maximum number of `(old_uuid, new_uuid)` GPU pairs permitted in a `Restore` request.
pub const MAX_UUID_PAIRS: usize = 64;

/// Maximum UTF-8 byte length of a display-only error detail string in a response.
pub const MAX_DETAIL_LEN: usize = 256;

const _: () = assert!(8 + MAX_UUID_PAIRS * 32 <= MAX_PAYLOAD_LEN);
const _: () = assert!(1 + 4 + 2 + MAX_DETAIL_LEN <= MAX_PAYLOAD_LEN);

/// Direction discriminant in [`FrameHeader`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum MessageKind {
    /// Request sent from orchestrator to callee.
    Request = 1,
    /// Response sent from callee to orchestrator.
    Response = 2,
}

impl MessageKind {
    /// Decode a wire `msg_kind` byte.
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Request),
            2 => Some(Self::Response),
            _ => None,
        }
    }
}

/// CUDA checkpoint operation discriminant on the wire.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CheckpointOp {
    /// Query `cuCheckpointProcessGetState`.
    GetState = 1,
    /// Query `cuCheckpointProcessGetRestoreThreadId`.
    GetRestoreThreadId = 2,
    /// Execute `cuCheckpointProcessLock`.
    Lock = 3,
    /// Execute `cuCheckpointProcessCheckpoint`.
    Checkpoint = 4,
    /// Execute `cuCheckpointProcessRestore`.
    Restore = 5,
    /// Execute `cuCheckpointProcessUnlock`.
    Unlock = 6,
}

impl CheckpointOp {
    /// Decode a wire operation discriminant (`1..=6`).
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::GetState),
            2 => Some(Self::GetRestoreThreadId),
            3 => Some(Self::Lock),
            4 => Some(Self::Checkpoint),
            5 => Some(Self::Restore),
            6 => Some(Self::Unlock),
            _ => None,
        }
    }
}

/// Wire status discriminant in a [`Response`] payload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ResponseStatus {
    /// Operation succeeded.
    Ok = 0,
    /// Lock timed out waiting for in-flight CUDA work to drain.
    LockTimeout = 1,
    /// Operation or CUDA checkpoint API is not supported by the callee.
    NotSupported = 2,
    /// Underlying CUDA driver returned a non-zero `CUresult`.
    CudaError = 3,
    /// Request was malformed.
    MalformedRequest = 4,
    /// Request used an unsupported wire version.
    UnsupportedVersion = 5,
    /// Request used an unknown or unsupported operation code.
    UnsupportedOp = 6,
}

impl ResponseStatus {
    /// Decode a wire status discriminant (`0..=6`).
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::LockTimeout),
            2 => Some(Self::NotSupported),
            3 => Some(Self::CudaError),
            4 => Some(Self::MalformedRequest),
            5 => Some(Self::UnsupportedVersion),
            6 => Some(Self::UnsupportedOp),
            _ => None,
        }
    }
}

/// Codec validation error for `"RVGC"` frames.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CodecError {
    /// Leading 4 bytes did not match [`CHECKPOINT_CALLER_MAGIC`].
    BadMagic([u8; 4]),
    /// Wire version was not [`CHECKPOINT_CALLER_VERSION`].
    UnsupportedVersion(u16),
    /// Wire op byte was not a known [`CheckpointOp`].
    UnsupportedOp(u8),
    /// Frame or declared payload exceeded [`MAX_FRAME_LEN`] / [`MAX_PAYLOAD_LEN`].
    FrameTooLarge { len: usize, max: usize },
    /// Input ended before the expected number of bytes was read.
    Truncated { expected: usize, actual: usize },
    /// Unexpected bytes remained after decoding a frame or payload.
    TrailingBytes(usize),
    /// Any structural or field validation error.
    Malformed(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic(m) => write!(f, "invalid RVGC frame magic: {m:02x?}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported RVGC wire version {v}"),
            Self::UnsupportedOp(op) => write!(f, "unsupported RVGC op {op}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "RVGC frame length {len} exceeds maximum {max}")
            }
            Self::Truncated { expected, actual } => {
                write!(
                    f,
                    "truncated RVGC frame: need {expected} bytes, got {actual}"
                )
            }
            Self::TrailingBytes(n) => write!(f, "unexpected {n} trailing byte(s) in RVGC frame"),
            Self::Malformed(msg) => write!(f, "malformed RVGC frame: {msg}"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Fixed 20-byte little-endian envelope header shared by requests and responses.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub msg_kind: MessageKind,
    pub raw_op: u8,
    pub seq: u64,
    pub payload_len: u32,
}

impl FrameHeader {
    /// Encode this header into 20 little-endian bytes.
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&CHECKPOINT_CALLER_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6] = self.msg_kind as u8;
        out[7] = self.raw_op;
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    /// Decode and validate framing integrity (magic, message kind, and payload length cap).
    ///
    /// Leaves `version` and `raw_op` unchecked so [`serve`] can drain a framed payload and
    /// return `UnsupportedVersion` / `UnsupportedOp` without losing stream synchronization.
    pub fn decode(bytes: &[u8; FRAME_HEADER_LEN]) -> Result<Self, CodecError> {
        let magic: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if magic != CHECKPOINT_CALLER_MAGIC {
            return Err(CodecError::BadMagic(magic));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        let msg_kind = MessageKind::from_u8(bytes[6])
            .ok_or_else(|| CodecError::Malformed(format!("invalid message kind {}", bytes[6])))?;
        let raw_op = bytes[7];
        let seq = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let payload_len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        if (payload_len as usize) > MAX_PAYLOAD_LEN {
            return Err(CodecError::FrameTooLarge {
                len: FRAME_HEADER_LEN.saturating_add(payload_len as usize),
                max: MAX_FRAME_LEN,
            });
        }
        Ok(Self {
            version,
            msg_kind,
            raw_op,
            seq,
            payload_len,
        })
    }
}

fn split_frame(frame: &[u8]) -> Result<(FrameHeader, &[u8]), CodecError> {
    if frame.len() > MAX_FRAME_LEN {
        return Err(CodecError::FrameTooLarge {
            len: frame.len(),
            max: MAX_FRAME_LEN,
        });
    }
    let raw_hdr: &[u8; FRAME_HEADER_LEN] = frame
        .get(..FRAME_HEADER_LEN)
        .and_then(|s| s.try_into().ok())
        .ok_or(CodecError::Truncated {
            expected: FRAME_HEADER_LEN,
            actual: frame.len(),
        })?;
    let header = FrameHeader::decode(raw_hdr)?;
    let expected_total = FRAME_HEADER_LEN + header.payload_len as usize;
    if frame.len() < expected_total {
        return Err(CodecError::Truncated {
            expected: expected_total,
            actual: frame.len(),
        });
    }
    if frame.len() > expected_total {
        return Err(CodecError::TrailingBytes(frame.len() - expected_total));
    }
    Ok((header, &frame[FRAME_HEADER_LEN..]))
}

/// Operation-specific parameters for a [`Request`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestKind {
    GetState,
    GetRestoreThreadId,
    Lock {
        timeout_ms: u32,
    },
    Checkpoint,
    Restore {
        uuid_pairs: Vec<([u8; 16], [u8; 16])>,
    },
    Unlock,
}

impl RequestKind {
    /// Return the [`CheckpointOp`] discriminant for this request kind.
    pub const fn op(&self) -> CheckpointOp {
        match self {
            Self::GetState => CheckpointOp::GetState,
            Self::GetRestoreThreadId => CheckpointOp::GetRestoreThreadId,
            Self::Lock { .. } => CheckpointOp::Lock,
            Self::Checkpoint => CheckpointOp::Checkpoint,
            Self::Restore { .. } => CheckpointOp::Restore,
            Self::Unlock => CheckpointOp::Unlock,
        }
    }
}

/// Request sent from the orchestrator to the remote callee.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub seq: u64,
    pub pid: i32,
    pub kind: RequestKind,
}

impl Request {
    /// Encode this request into a complete `"RVGC"` v1 wire frame.
    pub fn encode(&self) -> Result<Vec<u8>, CodecError> {
        if self.pid <= 0 {
            return Err(CodecError::Malformed(format!(
                "invalid target PID {} (must be > 0)",
                self.pid
            )));
        }

        let payload_len = match &self.kind {
            RequestKind::GetState
            | RequestKind::GetRestoreThreadId
            | RequestKind::Checkpoint
            | RequestKind::Unlock => 4,
            RequestKind::Lock { .. } => 8,
            RequestKind::Restore { uuid_pairs } => {
                if uuid_pairs.len() > MAX_UUID_PAIRS {
                    return Err(CodecError::Malformed(format!(
                        "restore UUID pair count {} exceeds maximum {MAX_UUID_PAIRS}",
                        uuid_pairs.len()
                    )));
                }
                8 + uuid_pairs.len() * 32
            }
        };

        let header = FrameHeader {
            version: CHECKPOINT_CALLER_VERSION,
            msg_kind: MessageKind::Request,
            raw_op: self.kind.op() as u8,
            seq: self.seq,
            payload_len: payload_len as u32,
        };

        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(&self.pid.to_le_bytes());
        match &self.kind {
            RequestKind::GetState
            | RequestKind::GetRestoreThreadId
            | RequestKind::Checkpoint
            | RequestKind::Unlock => {}
            RequestKind::Lock { timeout_ms } => {
                out.extend_from_slice(&timeout_ms.to_le_bytes());
            }
            RequestKind::Restore { uuid_pairs } => {
                out.extend_from_slice(&(uuid_pairs.len() as u32).to_le_bytes());
                for (old_uuid, new_uuid) in uuid_pairs {
                    out.extend_from_slice(old_uuid);
                    out.extend_from_slice(new_uuid);
                }
            }
        }
        Ok(out)
    }

    /// Decode and strictly validate a complete `"RVGC"` v1 request frame.
    pub fn decode(frame: &[u8]) -> Result<Self, CodecError> {
        let (header, payload) = split_frame(frame)?;
        Self::decode_parts(&header, payload)
    }

    fn decode_parts(header: &FrameHeader, payload: &[u8]) -> Result<Self, CodecError> {
        if header.msg_kind != MessageKind::Request {
            return Err(CodecError::Malformed(format!(
                "expected request message kind, got {}",
                header.msg_kind as u8
            )));
        }
        if header.version != CHECKPOINT_CALLER_VERSION {
            return Err(CodecError::UnsupportedVersion(header.version));
        }
        let op =
            CheckpointOp::from_u8(header.raw_op).ok_or(CodecError::UnsupportedOp(header.raw_op))?;

        let mut cur = Cursor::new(payload);
        let pid = cur.get_i32()?;
        if pid <= 0 {
            return Err(CodecError::Malformed(format!(
                "invalid target PID {pid} (must be > 0)"
            )));
        }

        let kind = match op {
            CheckpointOp::GetState => RequestKind::GetState,
            CheckpointOp::GetRestoreThreadId => RequestKind::GetRestoreThreadId,
            CheckpointOp::Lock => RequestKind::Lock {
                timeout_ms: cur.get_u32()?,
            },
            CheckpointOp::Checkpoint => RequestKind::Checkpoint,
            CheckpointOp::Restore => {
                let count = cur.get_u32()? as usize;
                if count > MAX_UUID_PAIRS {
                    return Err(CodecError::Malformed(format!(
                        "restore UUID pair count {count} exceeds maximum {MAX_UUID_PAIRS}"
                    )));
                }
                let needed = count * 32;
                if cur.remaining() < needed {
                    return Err(CodecError::Truncated {
                        expected: FRAME_HEADER_LEN + cur.pos + needed,
                        actual: FRAME_HEADER_LEN + payload.len(),
                    });
                }
                let mut uuid_pairs = Vec::with_capacity(count);
                for _ in 0..count {
                    let old_uuid = cur.get_array::<16>()?;
                    let new_uuid = cur.get_array::<16>()?;
                    uuid_pairs.push((old_uuid, new_uuid));
                }
                RequestKind::Restore { uuid_pairs }
            }
            CheckpointOp::Unlock => RequestKind::Unlock,
        };
        cur.finish()?;
        Ok(Self {
            seq: header.seq,
            pid,
            kind,
        })
    }
}

/// Payload body of a [`Response`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResponseBody {
    /// Successful completion for `Lock`, `Checkpoint`, `Restore`, or `Unlock`.
    Ack,
    /// Successful completion for `GetState`.
    State(CuCheckpointState),
    /// Successful completion for `GetRestoreThreadId`.
    RestoreThreadId(Option<u32>),
    /// Lock timed out waiting for in-flight CUDA work.
    LockTimeout { detail: String },
    /// Operation or API is not supported by the callee.
    NotSupported { detail: String },
    /// Underlying CUDA driver returned a non-zero `CUresult`.
    CudaError { code: i32, detail: String },
    /// Request was malformed.
    MalformedRequest { detail: String },
    /// Request used an unsupported protocol version.
    UnsupportedVersion { detail: String },
    /// Request used an unknown or unsupported operation code.
    UnsupportedOp { detail: String },
}

impl ResponseBody {
    /// Return the wire [`ResponseStatus`] for this body.
    pub const fn status(&self) -> ResponseStatus {
        match self {
            Self::Ack | Self::State(_) | Self::RestoreThreadId(_) => ResponseStatus::Ok,
            Self::LockTimeout { .. } => ResponseStatus::LockTimeout,
            Self::NotSupported { .. } => ResponseStatus::NotSupported,
            Self::CudaError { .. } => ResponseStatus::CudaError,
            Self::MalformedRequest { .. } => ResponseStatus::MalformedRequest,
            Self::UnsupportedVersion { .. } => ResponseStatus::UnsupportedVersion,
            Self::UnsupportedOp { .. } => ResponseStatus::UnsupportedOp,
        }
    }
}

/// Response sent from the remote callee to the orchestrator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub seq: u64,
    /// Echoed operation, or `None` for unframed / unknown-op protocol errors.
    pub op: Option<CheckpointOp>,
    pub body: ResponseBody,
}

impl Response {
    /// Return the wire [`ResponseStatus`] for this response.
    pub const fn status(&self) -> ResponseStatus {
        self.body.status()
    }

    /// Encode this response into a complete `"RVGC"` v1 wire frame.
    pub fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + 64);
        out.resize(FRAME_HEADER_LEN, 0);
        out.push(self.body.status() as u8);

        match &self.body {
            ResponseBody::Ack => {
                if !matches!(
                    self.op,
                    Some(
                        CheckpointOp::Lock
                            | CheckpointOp::Checkpoint
                            | CheckpointOp::Restore
                            | CheckpointOp::Unlock
                    )
                ) {
                    return Err(CodecError::Malformed(
                        "Ack response requires Lock, Checkpoint, Restore, or Unlock op".into(),
                    ));
                }
            }
            ResponseBody::State(state) => {
                if self.op != Some(CheckpointOp::GetState) {
                    return Err(CodecError::Malformed(
                        "State response requires GetState op".into(),
                    ));
                }
                out.extend_from_slice(&(*state as u32).to_le_bytes());
            }
            ResponseBody::RestoreThreadId(tid) => {
                if self.op != Some(CheckpointOp::GetRestoreThreadId) {
                    return Err(CodecError::Malformed(
                        "RestoreThreadId response requires GetRestoreThreadId op".into(),
                    ));
                }
                match tid {
                    None => out.push(0),
                    Some(0) => {
                        return Err(CodecError::Malformed(
                            "invalid restore TID 0 (must be > 0)".into(),
                        ));
                    }
                    Some(t) => {
                        out.push(1);
                        out.extend_from_slice(&t.to_le_bytes());
                    }
                }
            }
            ResponseBody::LockTimeout { detail } => {
                if self.op != Some(CheckpointOp::Lock) {
                    return Err(CodecError::Malformed(
                        "LockTimeout response requires Lock op".into(),
                    ));
                }
                put_detail(&mut out, detail)?;
            }
            ResponseBody::NotSupported { detail } => {
                if self.op.is_none() {
                    return Err(CodecError::Malformed(
                        "NotSupported response requires a known op".into(),
                    ));
                }
                put_detail(&mut out, detail)?;
            }
            ResponseBody::CudaError { code, detail } => {
                if self.op.is_none() {
                    return Err(CodecError::Malformed(
                        "CudaError response requires a known op".into(),
                    ));
                }
                out.extend_from_slice(&code.to_le_bytes());
                put_detail(&mut out, detail)?;
            }
            ResponseBody::MalformedRequest { detail }
            | ResponseBody::UnsupportedVersion { detail }
            | ResponseBody::UnsupportedOp { detail } => {
                put_detail(&mut out, detail)?;
            }
        }

        let header = FrameHeader {
            version: CHECKPOINT_CALLER_VERSION,
            msg_kind: MessageKind::Response,
            raw_op: self.op.map_or(0, |op| op as u8),
            seq: self.seq,
            payload_len: (out.len() - FRAME_HEADER_LEN) as u32,
        };
        out[..FRAME_HEADER_LEN].copy_from_slice(&header.encode());
        Ok(out)
    }

    /// Decode and strictly validate a complete `"RVGC"` v1 response frame.
    pub fn decode(frame: &[u8]) -> Result<Self, CodecError> {
        let (header, payload) = split_frame(frame)?;
        if header.msg_kind != MessageKind::Response {
            return Err(CodecError::Malformed(format!(
                "expected response message kind, got {}",
                header.msg_kind as u8
            )));
        }
        if header.version != CHECKPOINT_CALLER_VERSION {
            return Err(CodecError::UnsupportedVersion(header.version));
        }

        let op = if header.raw_op == 0 {
            None
        } else {
            Some(
                CheckpointOp::from_u8(header.raw_op)
                    .ok_or(CodecError::UnsupportedOp(header.raw_op))?,
            )
        };

        let mut cur = Cursor::new(payload);
        let raw_status = cur.get_u8()?;
        let status = ResponseStatus::from_u8(raw_status).ok_or_else(|| {
            CodecError::Malformed(format!("unknown response status {raw_status}"))
        })?;

        let body = match status {
            ResponseStatus::Ok => match op {
                Some(CheckpointOp::GetState) => {
                    let raw_state = cur.get_u32()?;
                    let state = CuCheckpointState::try_from_u32(raw_state).ok_or_else(|| {
                        CodecError::Malformed(format!("unknown CUDA checkpoint state {raw_state}"))
                    })?;
                    ResponseBody::State(state)
                }
                Some(CheckpointOp::GetRestoreThreadId) => {
                    let tid = match cur.get_u8()? {
                        0 => None,
                        1 => {
                            let t = cur.get_u32()?;
                            if t == 0 {
                                return Err(CodecError::Malformed(
                                    "invalid restore TID 0 (must be > 0)".into(),
                                ));
                            }
                            Some(t)
                        }
                        other => {
                            return Err(CodecError::Malformed(format!(
                                "invalid RestoreThreadId option tag {other}"
                            )));
                        }
                    };
                    ResponseBody::RestoreThreadId(tid)
                }
                Some(
                    CheckpointOp::Lock
                    | CheckpointOp::Checkpoint
                    | CheckpointOp::Restore
                    | CheckpointOp::Unlock,
                ) => ResponseBody::Ack,
                None => {
                    return Err(CodecError::Malformed(
                        "Ok response must carry a known op".into(),
                    ));
                }
            },
            ResponseStatus::LockTimeout => {
                if op != Some(CheckpointOp::Lock) {
                    return Err(CodecError::Malformed(
                        "LockTimeout response requires Lock op".into(),
                    ));
                }
                ResponseBody::LockTimeout {
                    detail: cur.get_detail()?,
                }
            }
            ResponseStatus::NotSupported => {
                if op.is_none() {
                    return Err(CodecError::Malformed(
                        "NotSupported response must carry a known op".into(),
                    ));
                }
                ResponseBody::NotSupported {
                    detail: cur.get_detail()?,
                }
            }
            ResponseStatus::CudaError => {
                if op.is_none() {
                    return Err(CodecError::Malformed(
                        "CudaError response must carry a known op".into(),
                    ));
                }
                let code = cur.get_i32()?;
                let detail = cur.get_detail()?;
                ResponseBody::CudaError { code, detail }
            }
            ResponseStatus::MalformedRequest => ResponseBody::MalformedRequest {
                detail: cur.get_detail()?,
            },
            ResponseStatus::UnsupportedVersion => ResponseBody::UnsupportedVersion {
                detail: cur.get_detail()?,
            },
            ResponseStatus::UnsupportedOp => ResponseBody::UnsupportedOp {
                detail: cur.get_detail()?,
            },
        };
        cur.finish()?;

        Ok(Self {
            seq: header.seq,
            op,
            body,
        })
    }
}

fn put_detail(out: &mut Vec<u8>, detail: &str) -> Result<(), CodecError> {
    if detail.len() > MAX_DETAIL_LEN {
        return Err(CodecError::Malformed(format!(
            "response detail length {} exceeds maximum {MAX_DETAIL_LEN}",
            detail.len()
        )));
    }
    out.extend_from_slice(&(detail.len() as u16).to_le_bytes());
    out.extend_from_slice(detail.as_bytes());
    Ok(())
}

/// Truncate a display string to at most `max_bytes` on a UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| CodecError::Malformed("cursor offset overflow".into()))?;
        if end > self.bytes.len() {
            return Err(CodecError::Truncated {
                expected: FRAME_HEADER_LEN + end,
                actual: FRAME_HEADER_LEN + self.bytes.len(),
            });
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        let s = self.take(N)?;
        Ok(s.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.get_array::<1>()?[0])
    }

    fn get_u16(&mut self) -> Result<u16, CodecError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u32(&mut self) -> Result<u32, CodecError> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_i32(&mut self) -> Result<i32, CodecError> {
        Ok(i32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_detail(&mut self) -> Result<String, CodecError> {
        let len = self.get_u16()? as usize;
        if len > MAX_DETAIL_LEN {
            return Err(CodecError::Malformed(format!(
                "response detail length {len} exceeds maximum {MAX_DETAIL_LEN}"
            )));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| CodecError::Malformed("invalid UTF-8 in response detail".into()))
    }

    fn finish(self) -> Result<(), CodecError> {
        if self.remaining() != 0 {
            return Err(CodecError::TrailingBytes(self.remaining()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Callee Trait & Sequential Server Loop
// ---------------------------------------------------------------------------

/// Raw CUDA checkpoint operations executed beside the target CUDA process.
pub trait CudaCheckpointCallee {
    fn get_state(&mut self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError>;
    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError>;
    fn lock(&mut self, pid: i32, timeout_ms: u32) -> Result<(), CudaCheckpointError>;
    fn checkpoint(&mut self, pid: i32) -> Result<(), CudaCheckpointError>;
    fn restore(
        &mut self,
        pid: i32,
        uuid_pairs: &[([u8; 16], [u8; 16])],
    ) -> Result<(), CudaCheckpointError>;
    fn unlock(&mut self, pid: i32) -> Result<(), CudaCheckpointError>;
}

impl CudaCheckpointCallee for LibcudaCheckpoint {
    fn get_state(&mut self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
        LibcudaCheckpoint::get_state(self, pid)
    }

    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        LibcudaCheckpoint::get_restore_tid(self, pid).map(Some)
    }

    fn lock(&mut self, pid: i32, timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        LibcudaCheckpoint::lock(self, pid, timeout_ms)
    }

    fn checkpoint(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        LibcudaCheckpoint::checkpoint(self, pid)
    }

    fn restore(
        &mut self,
        pid: i32,
        uuid_pairs: &[([u8; 16], [u8; 16])],
    ) -> Result<(), CudaCheckpointError> {
        LibcudaCheckpoint::restore(self, pid, uuid_pairs)
    }

    fn unlock(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        LibcudaCheckpoint::unlock(self, pid)
    }
}

enum HeaderRead {
    Eof,
    Truncated,
    Header([u8; FRAME_HEADER_LEN]),
}

fn read_header<R: Read>(reader: &mut R) -> io::Result<HeaderRead> {
    let mut buf = [0u8; FRAME_HEADER_LEN];
    let mut read = 0usize;
    while read < FRAME_HEADER_LEN {
        match reader.read(&mut buf[read..]) {
            Ok(0) => {
                return Ok(if read == 0 {
                    HeaderRead::Eof
                } else {
                    HeaderRead::Truncated
                });
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(HeaderRead::Header(buf))
}

fn write_response<W: Write>(writer: &mut W, resp: &Response) -> io::Result<()> {
    let encoded = resp
        .encode()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    writer.write_all(&encoded)?;
    writer.flush()
}

fn map_callee_error(op: CheckpointOp, err: CudaCheckpointError) -> ResponseBody {
    match err {
        CudaCheckpointError::Timeout if op == CheckpointOp::Lock => ResponseBody::LockTimeout {
            detail: "lock timed out".into(),
        },
        CudaCheckpointError::Timeout => ResponseBody::CudaError {
            code: CUDA_ERROR_TIMEOUT,
            detail: "timed out".into(),
        },
        CudaCheckpointError::NotSupported => ResponseBody::NotSupported {
            detail: "CUDA checkpoint API not supported".into(),
        },
        CudaCheckpointError::LibraryUnavailable(msg) => ResponseBody::NotSupported {
            detail: truncate_utf8(&msg, MAX_DETAIL_LEN),
        },
        CudaCheckpointError::SymbolMissing(sym) => ResponseBody::NotSupported {
            detail: truncate_utf8(&format!("missing symbol {sym}"), MAX_DETAIL_LEN),
        },
        CudaCheckpointError::InvalidPid => ResponseBody::MalformedRequest {
            detail: "invalid target PID".into(),
        },
        CudaCheckpointError::InvalidState => ResponseBody::CudaError {
            code: CUDA_ERROR_ILLEGAL_STATE,
            detail: "invalid checkpoint state".into(),
        },
        CudaCheckpointError::OutOfMemory => ResponseBody::CudaError {
            code: CUDA_ERROR_OUT_OF_MEMORY,
            detail: "out of memory".into(),
        },
        CudaCheckpointError::DriverError { code, op } => ResponseBody::CudaError {
            code,
            detail: truncate_utf8(op, MAX_DETAIL_LEN),
        },
    }
}

fn dispatch_request<C: CudaCheckpointCallee + ?Sized>(req: &Request, callee: &mut C) -> Response {
    let op = req.kind.op();
    let res = match &req.kind {
        RequestKind::GetState => callee.get_state(req.pid).map(ResponseBody::State),
        RequestKind::GetRestoreThreadId => match callee.get_restore_tid(req.pid) {
            Ok(Some(0)) => Ok(ResponseBody::CudaError {
                code: CUDA_ERROR_INVALID_VALUE,
                detail: "callee returned invalid restore TID 0".into(),
            }),
            Ok(tid) => Ok(ResponseBody::RestoreThreadId(tid)),
            Err(err) => Err(err),
        },
        RequestKind::Lock { timeout_ms } => callee
            .lock(req.pid, *timeout_ms)
            .map(|()| ResponseBody::Ack),
        RequestKind::Checkpoint => callee.checkpoint(req.pid).map(|()| ResponseBody::Ack),
        RequestKind::Restore { uuid_pairs } => callee
            .restore(req.pid, uuid_pairs)
            .map(|()| ResponseBody::Ack),
        RequestKind::Unlock => callee.unlock(req.pid).map(|()| ResponseBody::Ack),
    };
    Response {
        seq: req.seq,
        op: Some(op),
        body: res.unwrap_or_else(|err| map_callee_error(op, err)),
    }
}

fn malformed_response(seq: u64, op: Option<CheckpointOp>, detail: String) -> Response {
    Response {
        seq,
        op,
        body: ResponseBody::MalformedRequest {
            detail: truncate_utf8(&detail, MAX_DETAIL_LEN),
        },
    }
}

/// Serve `"RVGC"` v1 requests one at a time from `reader` and write responses to `writer`.
///
/// Returns `Ok(())` on clean EOF at a frame boundary. When a request has valid framing
/// (valid magic, message kind, and bounded payload length) but fails version, op, or
/// payload decoding, an error response is written and the loop continues. If framing is
/// lost (bad magic, invalid message kind, oversize length, or truncated frame), a
/// best-effort `MalformedRequest` response is written and the loop stops.
pub fn serve<R, W, C>(reader: &mut R, writer: &mut W, callee: &mut C) -> io::Result<()>
where
    R: Read,
    W: Write,
    C: CudaCheckpointCallee + ?Sized,
{
    let mut payload_buf = [0u8; MAX_PAYLOAD_LEN];

    loop {
        let raw_hdr = match read_header(reader)? {
            HeaderRead::Eof => return Ok(()),
            HeaderRead::Truncated => {
                let _ = write_response(
                    writer,
                    &malformed_response(0, None, "truncated request header".into()),
                );
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated RVGC request header",
                ));
            }
            HeaderRead::Header(h) => h,
        };

        let header = match FrameHeader::decode(&raw_hdr) {
            Ok(h) => h,
            Err(err) => {
                let _ = write_response(writer, &malformed_response(0, None, err.to_string()));
                return Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string()));
            }
        };

        let payload = &mut payload_buf[..header.payload_len as usize];
        if let Err(err) = reader.read_exact(payload) {
            let detail = if err.kind() == io::ErrorKind::UnexpectedEof {
                "truncated request payload".into()
            } else {
                format!("payload read error: {err}")
            };
            let _ = write_response(
                writer,
                &malformed_response(header.seq, CheckpointOp::from_u8(header.raw_op), detail),
            );
            return Err(err);
        }

        let resp = match Request::decode_parts(&header, payload) {
            Ok(req) => dispatch_request(&req, callee),
            Err(CodecError::UnsupportedVersion(v)) => Response {
                seq: header.seq,
                op: CheckpointOp::from_u8(header.raw_op),
                body: ResponseBody::UnsupportedVersion {
                    detail: truncate_utf8(&format!("unsupported version {v}"), MAX_DETAIL_LEN),
                },
            },
            Err(CodecError::UnsupportedOp(op)) => Response {
                seq: header.seq,
                op: None,
                body: ResponseBody::UnsupportedOp {
                    detail: truncate_utf8(&format!("unsupported op {op}"), MAX_DETAIL_LEN),
                },
            },
            Err(err) => malformed_response(
                header.seq,
                CheckpointOp::from_u8(header.raw_op),
                err.to_string(),
            ),
        };
        write_response(writer, &resp)?;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor as IoCursor;

    use super::CheckpointOp as Op;
    use super::CuCheckpointState as St;
    use super::RequestKind as Rk;
    use super::ResponseBody as Rb;
    use super::*;

    fn req(seq: u64, pid: i32, kind: RequestKind) -> Request {
        Request { seq, pid, kind }
    }

    fn resp(seq: u64, op: Option<CheckpointOp>, body: ResponseBody) -> Response {
        Response { seq, op, body }
    }

    fn sample_uuid(seed: u8) -> [u8; 16] {
        let mut out = [0u8; 16];
        for (i, b) in out.iter_mut().enumerate() {
            *b = seed.wrapping_add(i as u8);
        }
        out
    }

    #[test]
    fn request_roundtrip_all_ops_and_bounds() {
        let max_pairs: Vec<([u8; 16], [u8; 16])> = (0..MAX_UUID_PAIRS)
            .map(|i| (sample_uuid(i as u8), sample_uuid((i + 128) as u8)))
            .collect();

        let requests = vec![
            req(1, 42, Rk::GetState),
            req(2, 42, Rk::GetRestoreThreadId),
            req(3, 42, Rk::Lock { timeout_ms: 0 }),
            req(
                4,
                i32::MAX,
                Rk::Lock {
                    timeout_ms: u32::MAX,
                },
            ),
            req(5, 100, Rk::Checkpoint),
            req(6, 100, Rk::Restore { uuid_pairs: vec![] }),
            req(
                7,
                100,
                Rk::Restore {
                    uuid_pairs: vec![(sample_uuid(1), sample_uuid(2))],
                },
            ),
            req(
                8,
                100,
                Rk::Restore {
                    uuid_pairs: max_pairs,
                },
            ),
            req(u64::MAX, 1, Rk::Unlock),
        ];

        for r in &requests {
            let encoded = r.encode().expect("encode request");
            assert!(encoded.len() <= MAX_FRAME_LEN);
            let decoded = Request::decode(&encoded).expect("decode request");
            assert_eq!(&decoded, r);
            assert_eq!(decoded.encode().unwrap(), encoded);
        }
    }

    #[test]
    fn response_roundtrip_all_statuses_and_results() {
        let max_detail = "x".repeat(MAX_DETAIL_LEN);
        let responses = vec![
            resp(1, Some(Op::GetState), Rb::State(St::Running)),
            resp(2, Some(Op::GetState), Rb::State(St::Locked)),
            resp(3, Some(Op::GetState), Rb::State(St::Checkpointed)),
            resp(4, Some(Op::GetState), Rb::State(St::Failed)),
            resp(5, Some(Op::GetRestoreThreadId), Rb::RestoreThreadId(None)),
            resp(
                6,
                Some(Op::GetRestoreThreadId),
                Rb::RestoreThreadId(Some(98765)),
            ),
            resp(7, Some(Op::Lock), Rb::Ack),
            resp(8, Some(Op::Checkpoint), Rb::Ack),
            resp(9, Some(Op::Restore), Rb::Ack),
            resp(10, Some(Op::Unlock), Rb::Ack),
            resp(
                11,
                Some(Op::Lock),
                Rb::LockTimeout {
                    detail: "timed out".into(),
                },
            ),
            resp(
                12,
                Some(Op::Checkpoint),
                Rb::NotSupported {
                    detail: String::new(),
                },
            ),
            resp(
                13,
                Some(Op::Restore),
                Rb::CudaError {
                    code: CUDA_ERROR_ILLEGAL_STATE,
                    detail: max_detail,
                },
            ),
            resp(
                14,
                Some(Op::Unlock),
                Rb::CudaError {
                    code: -1,
                    detail: "negative code".into(),
                },
            ),
            resp(
                15,
                None,
                Rb::MalformedRequest {
                    detail: "bad framing".into(),
                },
            ),
            resp(
                16,
                Some(Op::Lock),
                Rb::MalformedRequest {
                    detail: "invalid pid".into(),
                },
            ),
            resp(
                17,
                None,
                Rb::UnsupportedVersion {
                    detail: "v9".into(),
                },
            ),
            resp(
                18,
                None,
                Rb::UnsupportedOp {
                    detail: "op 99".into(),
                },
            ),
        ];

        for r in &responses {
            let encoded = r.encode().expect("encode response");
            assert!(encoded.len() <= MAX_FRAME_LEN);
            let decoded = Response::decode(&encoded).expect("decode response");
            assert_eq!(&decoded, r);
            assert_eq!(decoded.encode().unwrap(), encoded);
        }
    }

    #[test]
    fn every_truncation_length_is_rejected() {
        let req_bytes = req(
            9,
            123,
            Rk::Restore {
                uuid_pairs: vec![(sample_uuid(10), sample_uuid(20))],
            },
        )
        .encode()
        .unwrap();

        for cut in 0..req_bytes.len() {
            assert!(matches!(
                Request::decode(&req_bytes[..cut]),
                Err(CodecError::Truncated { .. })
            ));
        }

        let resp_samples = [
            resp(1, Some(Op::GetState), Rb::State(St::Locked))
                .encode()
                .unwrap(),
            resp(
                2,
                Some(Op::GetRestoreThreadId),
                Rb::RestoreThreadId(Some(777)),
            )
            .encode()
            .unwrap(),
            resp(
                3,
                Some(Op::Checkpoint),
                Rb::CudaError {
                    code: 401,
                    detail: "illegal state".into(),
                },
            )
            .encode()
            .unwrap(),
        ];

        for sample in &resp_samples {
            for cut in 0..sample.len() {
                assert!(matches!(
                    Response::decode(&sample[..cut]),
                    Err(CodecError::Truncated { .. })
                ));
            }
        }
    }

    fn is_malformed<T>(r: Result<T, CodecError>) -> bool {
        matches!(r, Err(CodecError::Malformed(_)))
    }

    #[test]
    fn rejects_bad_magic_version_oversize_trailing_and_invalid_fields() {
        let valid_req = req(1, 10, Rk::Lock { timeout_ms: 500 }).encode().unwrap();
        let valid_resp = resp(1, Some(Op::Lock), Rb::Ack).encode().unwrap();

        let mut bad_magic = valid_req.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            Request::decode(&bad_magic),
            Err(CodecError::BadMagic(*b"XVGC"))
        );

        for bad_ver in [0u16, 2, u16::MAX] {
            let mut buf = valid_req.clone();
            buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            assert_eq!(
                Request::decode(&buf),
                Err(CodecError::UnsupportedVersion(bad_ver))
            );
        }

        assert!(is_malformed(Request::decode(&valid_resp)));
        assert!(is_malformed(Response::decode(&valid_req)));

        for bad_len in [(MAX_PAYLOAD_LEN + 1) as u32, u32::MAX] {
            let mut hdr = valid_req.clone();
            hdr[16..20].copy_from_slice(&bad_len.to_le_bytes());
            assert!(matches!(
                Request::decode(&hdr),
                Err(CodecError::FrameTooLarge { .. })
            ));
        }
        let huge_buf = vec![0u8; MAX_FRAME_LEN + 1];
        assert!(matches!(
            Request::decode(&huge_buf),
            Err(CodecError::FrameTooLarge { .. })
        ));
        assert!(matches!(
            Response::decode(&huge_buf),
            Err(CodecError::FrameTooLarge { .. })
        ));

        let mut trailing_req = valid_req.clone();
        trailing_req.push(0);
        assert_eq!(
            Request::decode(&trailing_req),
            Err(CodecError::TrailingBytes(1))
        );
        let mut trailing_resp = valid_resp.clone();
        trailing_resp.extend_from_slice(&[1, 2]);
        assert_eq!(
            Response::decode(&trailing_resp),
            Err(CodecError::TrailingBytes(2))
        );
        let mut inner_trailing = valid_req.clone();
        inner_trailing.push(0);
        inner_trailing[16..20].copy_from_slice(&9u32.to_le_bytes());
        assert_eq!(
            Request::decode(&inner_trailing),
            Err(CodecError::TrailingBytes(1))
        );

        for bad_op in [0u8, 7, 255] {
            let mut buf = valid_req.clone();
            buf[7] = bad_op;
            assert_eq!(
                Request::decode(&buf),
                Err(CodecError::UnsupportedOp(bad_op))
            );
        }
        let mut bad_resp_op = valid_resp.clone();
        bad_resp_op[7] = 7;
        assert_eq!(
            Response::decode(&bad_resp_op),
            Err(CodecError::UnsupportedOp(7))
        );

        let mut bad_status = valid_resp.clone();
        bad_status[FRAME_HEADER_LEN] = 7;
        assert!(is_malformed(Response::decode(&bad_status)));

        // LockTimeout is valid only for CheckpointOp::Lock (encode and decode).
        let lock_timeout_raw = resp(
            1,
            Some(Op::Lock),
            Rb::LockTimeout {
                detail: "late".into(),
            },
        )
        .encode()
        .unwrap();
        for bad_op in [
            None,
            Some(Op::GetState),
            Some(Op::GetRestoreThreadId),
            Some(Op::Checkpoint),
            Some(Op::Restore),
            Some(Op::Unlock),
        ] {
            assert!(is_malformed(
                resp(
                    1,
                    bad_op,
                    Rb::LockTimeout {
                        detail: "late".into()
                    }
                )
                .encode()
            ));
            let mut raw = lock_timeout_raw.clone();
            raw[7] = bad_op.map_or(0, |op| op as u8);
            assert!(is_malformed(Response::decode(&raw)));
        }

        // Ok, NotSupported, and CudaError all require a known op (encode and decode).
        for (sample, none_resp) in [
            (
                resp(1, Some(Op::Lock), Rb::Ack).encode().unwrap(),
                resp(1, None, Rb::Ack),
            ),
            (
                resp(1, Some(Op::GetState), Rb::State(St::Running))
                    .encode()
                    .unwrap(),
                resp(1, None, Rb::State(St::Running)),
            ),
            (
                resp(
                    1,
                    Some(Op::Checkpoint),
                    Rb::NotSupported {
                        detail: "no api".into(),
                    },
                )
                .encode()
                .unwrap(),
                resp(
                    1,
                    None,
                    Rb::NotSupported {
                        detail: "no api".into(),
                    },
                ),
            ),
            (
                resp(
                    1,
                    Some(Op::Restore),
                    Rb::CudaError {
                        code: CUDA_ERROR_ILLEGAL_STATE,
                        detail: "bad state".into(),
                    },
                )
                .encode()
                .unwrap(),
                resp(
                    1,
                    None,
                    Rb::CudaError {
                        code: CUDA_ERROR_ILLEGAL_STATE,
                        detail: "bad state".into(),
                    },
                ),
            ),
        ] {
            assert!(is_malformed(none_resp.encode()));
            let mut raw = sample;
            raw[7] = 0;
            assert!(is_malformed(Response::decode(&raw)));
        }

        let mut bad_state = resp(1, Some(Op::GetState), Rb::State(St::Running))
            .encode()
            .unwrap();
        bad_state[FRAME_HEADER_LEN + 1..FRAME_HEADER_LEN + 5].copy_from_slice(&99u32.to_le_bytes());
        assert!(is_malformed(Response::decode(&bad_state)));

        let mut zero_tid = resp(
            1,
            Some(Op::GetRestoreThreadId),
            Rb::RestoreThreadId(Some(1)),
        )
        .encode()
        .unwrap();
        zero_tid[FRAME_HEADER_LEN + 2..FRAME_HEADER_LEN + 6].copy_from_slice(&0u32.to_le_bytes());
        assert!(is_malformed(Response::decode(&zero_tid)));
        let mut bad_tag = zero_tid.clone();
        bad_tag[FRAME_HEADER_LEN + 1] = 2;
        assert!(is_malformed(Response::decode(&bad_tag)));

        let too_many_pairs = vec![([0u8; 16], [1u8; 16]); MAX_UUID_PAIRS + 1];
        assert!(is_malformed(
            req(
                1,
                10,
                Rk::Restore {
                    uuid_pairs: too_many_pairs
                }
            )
            .encode()
        ));
        let mut crafted = FrameHeader {
            version: CHECKPOINT_CALLER_VERSION,
            msg_kind: MessageKind::Request,
            raw_op: Op::Restore as u8,
            seq: 1,
            payload_len: 8,
        }
        .encode()
        .to_vec();
        crafted.extend_from_slice(&10i32.to_le_bytes());
        crafted.extend_from_slice(&((MAX_UUID_PAIRS + 1) as u32).to_le_bytes());
        assert!(is_malformed(Request::decode(&crafted)));

        let base_get = req(1, 1, Rk::GetState).encode().unwrap();
        for bad_pid in [0, -1, i32::MIN] {
            assert!(is_malformed(req(1, bad_pid, Rk::GetState).encode()));
            let mut raw = base_get.clone();
            raw[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 4].copy_from_slice(&bad_pid.to_le_bytes());
            assert!(is_malformed(Request::decode(&raw)));
        }

        assert!(is_malformed(
            resp(
                1,
                None,
                Rb::MalformedRequest {
                    detail: "a".repeat(MAX_DETAIL_LEN + 1)
                }
            )
            .encode()
        ));
        let mut bad_utf8 = resp(
            1,
            None,
            Rb::MalformedRequest {
                detail: "ab".into(),
            },
        )
        .encode()
        .unwrap();
        let len = bad_utf8.len();
        bad_utf8[len - 2..].copy_from_slice(&[0xFF, 0xFE]);
        assert!(is_malformed(Response::decode(&bad_utf8)));
    }

    struct DummyCallee {
        state: CuCheckpointState,
    }

    impl CudaCheckpointCallee for DummyCallee {
        fn get_state(&mut self, _pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
            Ok(self.state)
        }
        fn get_restore_tid(&mut self, _pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
            Ok(Some(555))
        }
        fn lock(&mut self, _pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
            self.state = St::Locked;
            Ok(())
        }
        fn checkpoint(&mut self, _pid: i32) -> Result<(), CudaCheckpointError> {
            Err(CudaCheckpointError::InvalidState)
        }
        fn restore(
            &mut self,
            _pid: i32,
            _uuid_pairs: &[([u8; 16], [u8; 16])],
        ) -> Result<(), CudaCheckpointError> {
            Ok(())
        }
        fn unlock(&mut self, _pid: i32) -> Result<(), CudaCheckpointError> {
            self.state = St::Running;
            Ok(())
        }
    }

    fn read_all_responses(bytes: &[u8]) -> Vec<Response> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < bytes.len() {
            let hdr_bytes: [u8; FRAME_HEADER_LEN] =
                bytes[pos..pos + FRAME_HEADER_LEN].try_into().unwrap();
            let hdr = FrameHeader::decode(&hdr_bytes).unwrap();
            let end = pos + FRAME_HEADER_LEN + hdr.payload_len as usize;
            out.push(Response::decode(&bytes[pos..end]).unwrap());
            pos = end;
        }
        out
    }

    #[test]
    fn serve_keeps_connection_on_framed_errors_and_stops_on_broken_framing() {
        let mut callee = DummyCallee { state: St::Running };

        let mut empty = IoCursor::new(Vec::<u8>::new());
        let mut out = Vec::new();
        serve(&mut empty, &mut out, &mut callee).unwrap();
        assert!(out.is_empty());

        let mut bad_ver = req(10, 1, Rk::GetState).encode().unwrap();
        bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
        let mut bad_op = req(11, 1, Rk::GetState).encode().unwrap();
        bad_op[7] = 99;
        let mut bad_pid = req(12, 1, Rk::GetState).encode().unwrap();
        bad_pid[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 4].copy_from_slice(&0i32.to_le_bytes());
        let good_req = req(13, 1, Rk::GetState).encode().unwrap();

        let mut stream = Vec::new();
        for f in [&bad_ver, &bad_op, &bad_pid, &good_req] {
            stream.extend_from_slice(f);
        }

        let mut writer = Vec::new();
        serve(&mut IoCursor::new(stream), &mut writer, &mut callee).unwrap();
        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 4);
        assert_eq!(
            (responses[0].seq, responses[0].status()),
            (10, ResponseStatus::UnsupportedVersion)
        );
        assert_eq!(
            (responses[1].seq, responses[1].status()),
            (11, ResponseStatus::UnsupportedOp)
        );
        assert_eq!(
            (responses[2].seq, responses[2].status()),
            (12, ResponseStatus::MalformedRequest)
        );
        assert_eq!(
            responses[3],
            resp(13, Some(Op::GetState), Rb::State(St::Running))
        );

        let mut broken = b"NOPE".repeat(5).to_vec();
        broken.extend_from_slice(&good_req);
        let mut writer = Vec::new();
        let err = serve(&mut IoCursor::new(broken), &mut writer, &mut callee).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].status(), ResponseStatus::MalformedRequest);
    }

    #[test]
    fn serve_handles_mid_header_eof_mid_payload_eof_and_payload_io_error() {
        let mut callee = DummyCallee { state: St::Running };
        let valid = req(7, 42, Rk::Lock { timeout_ms: 100 }).encode().unwrap();

        let mut writer = Vec::new();
        let err = serve(
            &mut IoCursor::new(valid[..8].to_vec()),
            &mut writer,
            &mut callee,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 1);
        assert_eq!((responses[0].seq, responses[0].op), (0, None));
        assert!(matches!(
            &responses[0].body,
            Rb::MalformedRequest { detail } if detail.contains("truncated request header")
        ));

        let mut writer = Vec::new();
        let err = serve(
            &mut IoCursor::new(valid[..FRAME_HEADER_LEN + 3].to_vec()),
            &mut writer,
            &mut callee,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 1);
        assert_eq!((responses[0].seq, responses[0].op), (7, Some(Op::Lock)));
        assert!(matches!(
            &responses[0].body,
            Rb::MalformedRequest { detail } if detail.contains("truncated request payload")
        ));

        struct FailAfterHeader(Vec<u8>, usize);
        impl Read for FailAfterHeader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.1 < self.0.len() {
                    let n = (self.0.len() - self.1).min(buf.len());
                    buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
                    self.1 += n;
                    return Ok(n);
                }
                Err(io::Error::new(io::ErrorKind::ConnectionReset, "peer reset"))
            }
        }
        let mut reader = FailAfterHeader(valid[..FRAME_HEADER_LEN].to_vec(), 0);
        let mut writer = Vec::new();
        let err = serve(&mut reader, &mut writer, &mut callee).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].seq, 7);
        assert!(matches!(
            &responses[0].body,
            Rb::MalformedRequest { detail }
                if !detail.contains("truncated") && detail.contains("peer reset")
        ));
    }
}
