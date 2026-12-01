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
    CuCheckpointState, CudaCheckpointError, LibcudaCheckpoint, validate_pid,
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
    /// Wire `msg_kind` byte was invalid or mismatched request vs response.
    InvalidMessageKind(u8),
    /// Frame or declared payload exceeded [`MAX_FRAME_LEN`] / [`MAX_PAYLOAD_LEN`].
    FrameTooLarge { len: usize, max: usize },
    /// Input ended before the expected number of bytes was read.
    Truncated { expected: usize, actual: usize },
    /// Unexpected bytes remained after decoding a frame or payload.
    TrailingBytes(usize),
    /// `Restore` carried more than [`MAX_UUID_PAIRS`] GPU UUID pairs.
    TooManyUuidPairs { count: usize, max: usize },
    /// Response detail string exceeded [`MAX_DETAIL_LEN`] bytes.
    DetailTooLong { len: usize, max: usize },
    /// Unknown [`ResponseStatus`] discriminant.
    InvalidStatus(u8),
    /// Unknown [`CuCheckpointState`] discriminant.
    InvalidState(u32),
    /// Target PID was non-positive (`<= 0`).
    InvalidPid(i32),
    /// Restore thread ID was zero.
    InvalidRestoreTid(u32),
    /// Any other structural violation (invalid UTF-8, invalid bool, op/body mismatch).
    Malformed(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic(m) => write!(f, "invalid RVGC frame magic: {m:02x?}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported RVGC wire version {v}"),
            Self::UnsupportedOp(op) => write!(f, "unsupported RVGC op {op}"),
            Self::InvalidMessageKind(k) => write!(f, "invalid RVGC message kind {k}"),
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
            Self::TooManyUuidPairs { count, max } => {
                write!(f, "restore UUID pair count {count} exceeds maximum {max}")
            }
            Self::DetailTooLong { len, max } => {
                write!(f, "response detail length {len} exceeds maximum {max}")
            }
            Self::InvalidStatus(s) => write!(f, "unknown RVGC response status {s}"),
            Self::InvalidState(s) => write!(f, "unknown CUDA checkpoint state {s}"),
            Self::InvalidPid(pid) => write!(f, "invalid target PID {pid} (must be > 0)"),
            Self::InvalidRestoreTid(tid) => write!(f, "invalid restore TID {tid} (must be > 0)"),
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
        let msg_kind =
            MessageKind::from_u8(bytes[6]).ok_or(CodecError::InvalidMessageKind(bytes[6]))?;
        let raw_op = bytes[7];
        let seq = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let payload_len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        if (payload_len as usize) > MAX_PAYLOAD_LEN {
            return Err(CodecError::FrameTooLarge {
                len: FRAME_HEADER_LEN + payload_len as usize,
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
            return Err(CodecError::InvalidPid(self.pid));
        }

        let payload_len = match &self.kind {
            RequestKind::GetState
            | RequestKind::GetRestoreThreadId
            | RequestKind::Checkpoint
            | RequestKind::Unlock => 4,
            RequestKind::Lock { .. } => 8,
            RequestKind::Restore { uuid_pairs } => {
                if uuid_pairs.len() > MAX_UUID_PAIRS {
                    return Err(CodecError::TooManyUuidPairs {
                        count: uuid_pairs.len(),
                        max: MAX_UUID_PAIRS,
                    });
                }
                8 + uuid_pairs.len() * 32
            }
        };

        if payload_len > MAX_PAYLOAD_LEN {
            return Err(CodecError::FrameTooLarge {
                len: FRAME_HEADER_LEN + payload_len,
                max: MAX_FRAME_LEN,
            });
        }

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
        if frame.len() > MAX_FRAME_LEN {
            return Err(CodecError::FrameTooLarge {
                len: frame.len(),
                max: MAX_FRAME_LEN,
            });
        }
        if frame.len() < FRAME_HEADER_LEN {
            return Err(CodecError::Truncated {
                expected: FRAME_HEADER_LEN,
                actual: frame.len(),
            });
        }
        let raw_hdr: [u8; FRAME_HEADER_LEN] = frame[..FRAME_HEADER_LEN].try_into().unwrap();
        let header = FrameHeader::decode(&raw_hdr)?;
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
        Self::decode_parts(&header, &frame[FRAME_HEADER_LEN..])
    }

    fn decode_parts(header: &FrameHeader, payload: &[u8]) -> Result<Self, CodecError> {
        if header.msg_kind != MessageKind::Request {
            return Err(CodecError::InvalidMessageKind(header.msg_kind as u8));
        }
        if header.version != CHECKPOINT_CALLER_VERSION {
            return Err(CodecError::UnsupportedVersion(header.version));
        }
        let op =
            CheckpointOp::from_u8(header.raw_op).ok_or(CodecError::UnsupportedOp(header.raw_op))?;

        let mut cur = Cursor::new(payload);
        let pid = cur.get_i32()?;
        if pid <= 0 {
            return Err(CodecError::InvalidPid(pid));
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
                    return Err(CodecError::TooManyUuidPairs {
                        count,
                        max: MAX_UUID_PAIRS,
                    });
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
        let mut payload = Vec::with_capacity(64);
        payload.push(self.body.status() as u8);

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
                payload.extend_from_slice(&(*state as u32).to_le_bytes());
            }
            ResponseBody::RestoreThreadId(tid) => {
                if self.op != Some(CheckpointOp::GetRestoreThreadId) {
                    return Err(CodecError::Malformed(
                        "RestoreThreadId response requires GetRestoreThreadId op".into(),
                    ));
                }
                match tid {
                    None => payload.push(0),
                    Some(0) => return Err(CodecError::InvalidRestoreTid(0)),
                    Some(t) => {
                        payload.push(1);
                        payload.extend_from_slice(&t.to_le_bytes());
                    }
                }
            }
            ResponseBody::LockTimeout { detail } | ResponseBody::NotSupported { detail } => {
                if self.op.is_none() {
                    return Err(CodecError::Malformed(
                        "operation error response requires a known op".into(),
                    ));
                }
                put_detail(&mut payload, detail)?;
            }
            ResponseBody::CudaError { code, detail } => {
                if self.op.is_none() {
                    return Err(CodecError::Malformed(
                        "CudaError response requires a known op".into(),
                    ));
                }
                payload.extend_from_slice(&code.to_le_bytes());
                put_detail(&mut payload, detail)?;
            }
            ResponseBody::MalformedRequest { detail }
            | ResponseBody::UnsupportedVersion { detail }
            | ResponseBody::UnsupportedOp { detail } => {
                put_detail(&mut payload, detail)?;
            }
        }

        if payload.len() > MAX_PAYLOAD_LEN {
            return Err(CodecError::FrameTooLarge {
                len: FRAME_HEADER_LEN + payload.len(),
                max: MAX_FRAME_LEN,
            });
        }

        let header = FrameHeader {
            version: CHECKPOINT_CALLER_VERSION,
            msg_kind: MessageKind::Response,
            raw_op: self.op.map_or(0, |op| op as u8),
            seq: self.seq,
            payload_len: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Decode and strictly validate a complete `"RVGC"` v1 response frame.
    pub fn decode(frame: &[u8]) -> Result<Self, CodecError> {
        if frame.len() > MAX_FRAME_LEN {
            return Err(CodecError::FrameTooLarge {
                len: frame.len(),
                max: MAX_FRAME_LEN,
            });
        }
        if frame.len() < FRAME_HEADER_LEN {
            return Err(CodecError::Truncated {
                expected: FRAME_HEADER_LEN,
                actual: frame.len(),
            });
        }
        let raw_hdr: [u8; FRAME_HEADER_LEN] = frame[..FRAME_HEADER_LEN].try_into().unwrap();
        let header = FrameHeader::decode(&raw_hdr)?;
        if header.msg_kind != MessageKind::Response {
            return Err(CodecError::InvalidMessageKind(header.msg_kind as u8));
        }
        if header.version != CHECKPOINT_CALLER_VERSION {
            return Err(CodecError::UnsupportedVersion(header.version));
        }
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

        let op = if header.raw_op == 0 {
            None
        } else {
            Some(
                CheckpointOp::from_u8(header.raw_op)
                    .ok_or(CodecError::UnsupportedOp(header.raw_op))?,
            )
        };

        let mut cur = Cursor::new(&frame[FRAME_HEADER_LEN..]);
        let raw_status = cur.get_u8()?;
        let status =
            ResponseStatus::from_u8(raw_status).ok_or(CodecError::InvalidStatus(raw_status))?;

        let body = match status {
            ResponseStatus::Ok => match op {
                Some(CheckpointOp::GetState) => {
                    let raw_state = cur.get_u32()?;
                    let state = CuCheckpointState::try_from_u32(raw_state)
                        .ok_or(CodecError::InvalidState(raw_state))?;
                    ResponseBody::State(state)
                }
                Some(CheckpointOp::GetRestoreThreadId) => {
                    let tid = match cur.get_u8()? {
                        0 => None,
                        1 => {
                            let t = cur.get_u32()?;
                            if t == 0 {
                                return Err(CodecError::InvalidRestoreTid(0));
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
                if op.is_none() {
                    return Err(CodecError::Malformed(
                        "LockTimeout response must carry a known op".into(),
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
        return Err(CodecError::DetailTooLong {
            len: detail.len(),
            max: MAX_DETAIL_LEN,
        });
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
            return Err(CodecError::DetailTooLong {
                len,
                max: MAX_DETAIL_LEN,
            });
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

fn read_exact_bytes<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<()> {
    let mut read = 0usize;
    while read < buf.len() {
        match reader.read(&mut buf[read..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated RVGC request payload",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_response<W: Write>(writer: &mut W, resp: &Response) -> io::Result<()> {
    let encoded = resp
        .encode()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    writer.write_all(&encoded)?;
    writer.flush()
}

fn map_callee_error(err: CudaCheckpointError) -> ResponseBody {
    match err {
        CudaCheckpointError::Timeout => ResponseBody::LockTimeout {
            detail: "lock timed out".into(),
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
    let body = if validate_pid(req.pid).is_err() {
        ResponseBody::MalformedRequest {
            detail: "invalid target PID".into(),
        }
    } else {
        match &req.kind {
            RequestKind::GetState => match callee.get_state(req.pid) {
                Ok(state) => ResponseBody::State(state),
                Err(err) => map_callee_error(err),
            },
            RequestKind::GetRestoreThreadId => match callee.get_restore_tid(req.pid) {
                Ok(Some(0)) => ResponseBody::CudaError {
                    code: CUDA_ERROR_INVALID_VALUE,
                    detail: "callee returned invalid restore TID 0".into(),
                },
                Ok(tid) => ResponseBody::RestoreThreadId(tid),
                Err(err) => map_callee_error(err),
            },
            RequestKind::Lock { timeout_ms } => match callee.lock(req.pid, *timeout_ms) {
                Ok(()) => ResponseBody::Ack,
                Err(err) => map_callee_error(err),
            },
            RequestKind::Checkpoint => match callee.checkpoint(req.pid) {
                Ok(()) => ResponseBody::Ack,
                Err(err) => map_callee_error(err),
            },
            RequestKind::Restore { uuid_pairs } => match callee.restore(req.pid, uuid_pairs) {
                Ok(()) => ResponseBody::Ack,
                Err(err) => map_callee_error(err),
            },
            RequestKind::Unlock => match callee.unlock(req.pid) {
                Ok(()) => ResponseBody::Ack,
                Err(err) => map_callee_error(err),
            },
        }
    };
    Response {
        seq: req.seq,
        op: Some(op),
        body,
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
    // Single fixed-size scratch buffer; never allocates from untrusted frame lengths.
    let mut payload_buf = [0u8; MAX_PAYLOAD_LEN];

    loop {
        let raw_hdr = match read_header(reader)? {
            HeaderRead::Eof => return Ok(()),
            HeaderRead::Truncated => {
                let resp = Response {
                    seq: 0,
                    op: None,
                    body: ResponseBody::MalformedRequest {
                        detail: "truncated request header".into(),
                    },
                };
                let _ = write_response(writer, &resp);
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
                // Framing is no longer trustworthy; notify peer best-effort and stop.
                let resp = Response {
                    seq: 0,
                    op: None,
                    body: ResponseBody::MalformedRequest {
                        detail: truncate_utf8(&err.to_string(), MAX_DETAIL_LEN),
                    },
                };
                let _ = write_response(writer, &resp);
                return Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string()));
            }
        };

        let payload = &mut payload_buf[..header.payload_len as usize];
        if let Err(err) = read_exact_bytes(reader, payload) {
            let resp = Response {
                seq: header.seq,
                op: CheckpointOp::from_u8(header.raw_op),
                body: ResponseBody::MalformedRequest {
                    detail: "truncated request payload".into(),
                },
            };
            let _ = write_response(writer, &resp);
            return Err(err);
        }

        // Framing is intact; every failure from here keeps the connection synchronized.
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
            Err(err) => Response {
                seq: header.seq,
                op: CheckpointOp::from_u8(header.raw_op),
                body: ResponseBody::MalformedRequest {
                    detail: truncate_utf8(&err.to_string(), MAX_DETAIL_LEN),
                },
            },
        };
        write_response(writer, &resp)?;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor as IoCursor;

    use super::*;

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
            Request {
                seq: 1,
                pid: 42,
                kind: RequestKind::GetState,
            },
            Request {
                seq: 2,
                pid: 42,
                kind: RequestKind::GetRestoreThreadId,
            },
            Request {
                seq: 3,
                pid: 42,
                kind: RequestKind::Lock { timeout_ms: 0 },
            },
            Request {
                seq: 4,
                pid: i32::MAX,
                kind: RequestKind::Lock {
                    timeout_ms: u32::MAX,
                },
            },
            Request {
                seq: 5,
                pid: 100,
                kind: RequestKind::Checkpoint,
            },
            Request {
                seq: 6,
                pid: 100,
                kind: RequestKind::Restore {
                    uuid_pairs: Vec::new(),
                },
            },
            Request {
                seq: 7,
                pid: 100,
                kind: RequestKind::Restore {
                    uuid_pairs: vec![(sample_uuid(1), sample_uuid(2))],
                },
            },
            Request {
                seq: 8,
                pid: 100,
                kind: RequestKind::Restore {
                    uuid_pairs: max_pairs,
                },
            },
            Request {
                seq: u64::MAX,
                pid: 1,
                kind: RequestKind::Unlock,
            },
        ];

        for req in &requests {
            let encoded = req.encode().expect("encode request");
            assert!(encoded.len() <= MAX_FRAME_LEN);
            let decoded = Request::decode(&encoded).expect("decode request");
            assert_eq!(&decoded, req);
            // Determinism: re-encoding produces byte-identical output.
            assert_eq!(decoded.encode().unwrap(), encoded);
        }
    }

    #[test]
    fn response_roundtrip_all_statuses_and_results() {
        let max_detail = "x".repeat(MAX_DETAIL_LEN);
        let responses = vec![
            Response {
                seq: 1,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Running),
            },
            Response {
                seq: 2,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Locked),
            },
            Response {
                seq: 3,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Checkpointed),
            },
            Response {
                seq: 4,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Failed),
            },
            Response {
                seq: 5,
                op: Some(CheckpointOp::GetRestoreThreadId),
                body: ResponseBody::RestoreThreadId(None),
            },
            Response {
                seq: 6,
                op: Some(CheckpointOp::GetRestoreThreadId),
                body: ResponseBody::RestoreThreadId(Some(98765)),
            },
            Response {
                seq: 7,
                op: Some(CheckpointOp::Lock),
                body: ResponseBody::Ack,
            },
            Response {
                seq: 8,
                op: Some(CheckpointOp::Checkpoint),
                body: ResponseBody::Ack,
            },
            Response {
                seq: 9,
                op: Some(CheckpointOp::Restore),
                body: ResponseBody::Ack,
            },
            Response {
                seq: 10,
                op: Some(CheckpointOp::Unlock),
                body: ResponseBody::Ack,
            },
            Response {
                seq: 11,
                op: Some(CheckpointOp::Lock),
                body: ResponseBody::LockTimeout {
                    detail: "timed out".into(),
                },
            },
            Response {
                seq: 12,
                op: Some(CheckpointOp::Checkpoint),
                body: ResponseBody::NotSupported {
                    detail: String::new(),
                },
            },
            Response {
                seq: 13,
                op: Some(CheckpointOp::Restore),
                body: ResponseBody::CudaError {
                    code: CUDA_ERROR_ILLEGAL_STATE,
                    detail: max_detail,
                },
            },
            Response {
                seq: 14,
                op: Some(CheckpointOp::Unlock),
                body: ResponseBody::CudaError {
                    code: -1,
                    detail: "negative code".into(),
                },
            },
            Response {
                seq: 15,
                op: None,
                body: ResponseBody::MalformedRequest {
                    detail: "bad framing".into(),
                },
            },
            Response {
                seq: 16,
                op: Some(CheckpointOp::Lock),
                body: ResponseBody::MalformedRequest {
                    detail: "invalid pid".into(),
                },
            },
            Response {
                seq: 17,
                op: None,
                body: ResponseBody::UnsupportedVersion {
                    detail: "v9".into(),
                },
            },
            Response {
                seq: 18,
                op: None,
                body: ResponseBody::UnsupportedOp {
                    detail: "op 99".into(),
                },
            },
        ];

        for resp in &responses {
            let encoded = resp.encode().expect("encode response");
            assert!(encoded.len() <= MAX_FRAME_LEN);
            let decoded = Response::decode(&encoded).expect("decode response");
            assert_eq!(&decoded, resp);
            assert_eq!(decoded.encode().unwrap(), encoded);
        }
    }

    #[test]
    fn every_truncation_length_is_rejected() {
        let req_bytes = Request {
            seq: 9,
            pid: 123,
            kind: RequestKind::Restore {
                uuid_pairs: vec![(sample_uuid(10), sample_uuid(20))],
            },
        }
        .encode()
        .unwrap();

        for cut in 0..req_bytes.len() {
            assert!(
                matches!(
                    Request::decode(&req_bytes[..cut]),
                    Err(CodecError::Truncated { .. })
                ),
                "request truncation at {cut} must fail"
            );
        }

        let resp_samples = [
            Response {
                seq: 1,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Locked),
            }
            .encode()
            .unwrap(),
            Response {
                seq: 2,
                op: Some(CheckpointOp::GetRestoreThreadId),
                body: ResponseBody::RestoreThreadId(Some(777)),
            }
            .encode()
            .unwrap(),
            Response {
                seq: 3,
                op: Some(CheckpointOp::Checkpoint),
                body: ResponseBody::CudaError {
                    code: 401,
                    detail: "illegal state".into(),
                },
            }
            .encode()
            .unwrap(),
        ];

        for sample in &resp_samples {
            for cut in 0..sample.len() {
                assert!(
                    matches!(
                        Response::decode(&sample[..cut]),
                        Err(CodecError::Truncated { .. })
                    ),
                    "response truncation at {cut} must fail"
                );
            }
        }
    }

    #[test]
    fn rejects_bad_magic_version_oversize_trailing_and_invalid_fields() {
        let valid_req = Request {
            seq: 1,
            pid: 10,
            kind: RequestKind::Lock { timeout_ms: 500 },
        }
        .encode()
        .unwrap();

        // Bad magic.
        let mut bad_magic = valid_req.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            Request::decode(&bad_magic),
            Err(CodecError::BadMagic(*b"XVGC"))
        );

        // Bad version.
        for bad_ver in [0u16, 2, u16::MAX] {
            let mut buf = valid_req.clone();
            buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            assert_eq!(
                Request::decode(&buf),
                Err(CodecError::UnsupportedVersion(bad_ver))
            );
        }

        // Wrong message kind (response decoded as request, request decoded as response).
        let valid_resp = Response {
            seq: 1,
            op: Some(CheckpointOp::Lock),
            body: ResponseBody::Ack,
        }
        .encode()
        .unwrap();
        assert_eq!(
            Request::decode(&valid_resp),
            Err(CodecError::InvalidMessageKind(MessageKind::Response as u8))
        );
        assert_eq!(
            Response::decode(&valid_req),
            Err(CodecError::InvalidMessageKind(MessageKind::Request as u8))
        );

        // Oversize declared length in header and oversize total buffer.
        let mut oversize_hdr = valid_req.clone();
        oversize_hdr[16..20].copy_from_slice(&((MAX_PAYLOAD_LEN + 1) as u32).to_le_bytes());
        assert!(matches!(
            Request::decode(&oversize_hdr),
            Err(CodecError::FrameTooLarge { .. })
        ));
        let huge_buf = vec![0u8; MAX_FRAME_LEN + 1];
        assert!(matches!(
            Request::decode(&huge_buf),
            Err(CodecError::FrameTooLarge { .. })
        ));
        assert!(matches!(
            Response::decode(&huge_buf),
            Err(CodecError::FrameTooLarge { .. })
        ));

        // Trailing bytes after declared frame.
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

        // Trailing bytes inside declared payload_len.
        let mut inner_trailing = valid_req.clone();
        inner_trailing.push(0);
        inner_trailing[16..20].copy_from_slice(&9u32.to_le_bytes());
        assert_eq!(
            Request::decode(&inner_trailing),
            Err(CodecError::TrailingBytes(1))
        );

        // Unknown op in request (0 and 7) and response (7).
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

        // Unknown status in response.
        let mut bad_status = valid_resp.clone();
        bad_status[FRAME_HEADER_LEN] = 7;
        assert_eq!(
            Response::decode(&bad_status),
            Err(CodecError::InvalidStatus(7))
        );

        // Invalid CuCheckpointState in GetState response.
        let mut bad_state = Response {
            seq: 1,
            op: Some(CheckpointOp::GetState),
            body: ResponseBody::State(CuCheckpointState::Running),
        }
        .encode()
        .unwrap();
        bad_state[FRAME_HEADER_LEN + 1..FRAME_HEADER_LEN + 5].copy_from_slice(&99u32.to_le_bytes());
        assert_eq!(
            Response::decode(&bad_state),
            Err(CodecError::InvalidState(99))
        );

        // Invalid restore TID (0) and invalid option tag (2).
        let mut zero_tid = Response {
            seq: 1,
            op: Some(CheckpointOp::GetRestoreThreadId),
            body: ResponseBody::RestoreThreadId(Some(1)),
        }
        .encode()
        .unwrap();
        zero_tid[FRAME_HEADER_LEN + 2..FRAME_HEADER_LEN + 6].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            Response::decode(&zero_tid),
            Err(CodecError::InvalidRestoreTid(0))
        );
        let mut bad_tag = zero_tid.clone();
        bad_tag[FRAME_HEADER_LEN + 1] = 2;
        assert!(matches!(
            Response::decode(&bad_tag),
            Err(CodecError::Malformed(_))
        ));

        // Too many UUID pairs (encode and decode).
        let too_many_pairs = vec![([0u8; 16], [1u8; 16]); MAX_UUID_PAIRS + 1];
        assert_eq!(
            Request {
                seq: 1,
                pid: 10,
                kind: RequestKind::Restore {
                    uuid_pairs: too_many_pairs,
                },
            }
            .encode(),
            Err(CodecError::TooManyUuidPairs {
                count: MAX_UUID_PAIRS + 1,
                max: MAX_UUID_PAIRS,
            })
        );
        // Crafted frame claiming MAX_UUID_PAIRS + 1 pairs within MAX_FRAME_LEN.
        let mut crafted = FrameHeader {
            version: CHECKPOINT_CALLER_VERSION,
            msg_kind: MessageKind::Request,
            raw_op: CheckpointOp::Restore as u8,
            seq: 1,
            payload_len: 8,
        }
        .encode()
        .to_vec();
        crafted.extend_from_slice(&10i32.to_le_bytes());
        crafted.extend_from_slice(&((MAX_UUID_PAIRS + 1) as u32).to_le_bytes());
        assert_eq!(
            Request::decode(&crafted),
            Err(CodecError::TooManyUuidPairs {
                count: MAX_UUID_PAIRS + 1,
                max: MAX_UUID_PAIRS,
            })
        );

        // Invalid PID (0 and -1) on encode and decode.
        for bad_pid in [0, -1, i32::MIN] {
            assert_eq!(
                Request {
                    seq: 1,
                    pid: bad_pid,
                    kind: RequestKind::GetState,
                }
                .encode(),
                Err(CodecError::InvalidPid(bad_pid))
            );
            let mut raw = Request {
                seq: 1,
                pid: 1,
                kind: RequestKind::GetState,
            }
            .encode()
            .unwrap();
            raw[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 4].copy_from_slice(&bad_pid.to_le_bytes());
            assert_eq!(Request::decode(&raw), Err(CodecError::InvalidPid(bad_pid)));
        }

        // Oversize detail string (encode and decode) and invalid UTF-8 detail.
        assert_eq!(
            Response {
                seq: 1,
                op: None,
                body: ResponseBody::MalformedRequest {
                    detail: "a".repeat(MAX_DETAIL_LEN + 1),
                },
            }
            .encode(),
            Err(CodecError::DetailTooLong {
                len: MAX_DETAIL_LEN + 1,
                max: MAX_DETAIL_LEN,
            })
        );
        let mut bad_utf8 = Response {
            seq: 1,
            op: None,
            body: ResponseBody::MalformedRequest {
                detail: "ab".into(),
            },
        }
        .encode()
        .unwrap();
        let len = bad_utf8.len();
        bad_utf8[len - 2] = 0xFF;
        bad_utf8[len - 1] = 0xFE;
        assert!(matches!(
            Response::decode(&bad_utf8),
            Err(CodecError::Malformed(_))
        ));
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
            self.state = CuCheckpointState::Locked;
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
            self.state = CuCheckpointState::Running;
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
        let mut callee = DummyCallee {
            state: CuCheckpointState::Running,
        };

        // Empty stream -> clean EOF.
        let mut empty = IoCursor::new(Vec::<u8>::new());
        let mut out = Vec::new();
        serve(&mut empty, &mut out, &mut callee).unwrap();
        assert!(out.is_empty());

        // Framed bad version + framed unknown op + framed invalid PID + valid GetState.
        let mut bad_ver = Request {
            seq: 10,
            pid: 1,
            kind: RequestKind::GetState,
        }
        .encode()
        .unwrap();
        bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());

        let mut bad_op = Request {
            seq: 11,
            pid: 1,
            kind: RequestKind::GetState,
        }
        .encode()
        .unwrap();
        bad_op[7] = 99;

        let mut bad_pid = Request {
            seq: 12,
            pid: 1,
            kind: RequestKind::GetState,
        }
        .encode()
        .unwrap();
        bad_pid[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 4].copy_from_slice(&0i32.to_le_bytes());

        let good_req = Request {
            seq: 13,
            pid: 1,
            kind: RequestKind::GetState,
        }
        .encode()
        .unwrap();

        let mut stream = Vec::new();
        stream.extend_from_slice(&bad_ver);
        stream.extend_from_slice(&bad_op);
        stream.extend_from_slice(&bad_pid);
        stream.extend_from_slice(&good_req);

        let mut reader = IoCursor::new(stream);
        let mut writer = Vec::new();
        serve(&mut reader, &mut writer, &mut callee).unwrap();

        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 4);
        assert_eq!(responses[0].seq, 10);
        assert_eq!(responses[0].status(), ResponseStatus::UnsupportedVersion);
        assert_eq!(responses[1].seq, 11);
        assert_eq!(responses[1].status(), ResponseStatus::UnsupportedOp);
        assert_eq!(responses[2].seq, 12);
        assert_eq!(responses[2].status(), ResponseStatus::MalformedRequest);
        assert_eq!(
            responses[3],
            Response {
                seq: 13,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Running),
            }
        );

        // Broken framing (bad magic) followed by a valid request -> responds MalformedRequest
        // and stops without processing the following request.
        let mut broken = b"NOPE".repeat(5).to_vec();
        broken.extend_from_slice(&good_req);
        let mut reader = IoCursor::new(broken);
        let mut writer = Vec::new();
        let err = serve(&mut reader, &mut writer, &mut callee).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let responses = read_all_responses(&writer);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].status(), ResponseStatus::MalformedRequest);
    }
}
