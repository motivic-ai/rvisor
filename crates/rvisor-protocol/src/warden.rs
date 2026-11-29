//! Minimal versioned control-socket wire messages between `rvisor-worker` and
//! `rvisor-warden`.
//!
//! A warden binds one listening Unix socket and never connects out; the worker
//! connects to it and speaks these framed messages using [`FrameHeader`].

use crate::ids::{Attempt, BlobId, PlacementEpoch, SandboxId, WorkerId};
use crate::records::ExitRecord;
use crate::worker::{Cursor, FrameHeader, put_str, put_u32, put_u64};
use crate::{PROTOCOL_VERSION, WireError};

/// Cold-boot start instruction sent from the worker to a newly spawned warden.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenStartColdBoot {
    pub sandbox_id: SandboxId,
    pub worker_id: WorkerId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub spec_blob: BlobId,
    pub image_blob: BlobId,
    /// Monotonic lease fence deadline relative to receipt, in milliseconds.
    pub lease_deadline_ms: u64,
}

/// Termination instruction sent from the worker to the warden.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenTerminate {
    pub grace_ms: u32,
}

/// Current warden lifecycle state reported on status query.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum WardenStatus {
    Idle = 0,
    Running = 1,
    Exited = 2,
}

/// Framed messages spoken over the warden's control listening socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WardenControlMessage {
    StartColdBoot(WardenStartColdBoot),
    Ready,
    Terminate(WardenTerminate),
    QueryStatus,
    Status(WardenStatus),
    Exited(ExitRecord),
    Error { code: i32, message: String },
}

impl WardenControlMessage {
    const MSG_START_COLD_BOOT: u16 = 101;
    const MSG_READY: u16 = 102;
    const MSG_TERMINATE: u16 = 103;
    const MSG_QUERY_STATUS: u16 = 104;
    const MSG_STATUS: u16 = 105;
    const MSG_EXITED: u16 = 106;
    const MSG_ERROR: u16 = 107;

    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        let mut payload = Vec::new();
        let msg_type = match self {
            Self::StartColdBoot(m) => {
                payload.extend_from_slice(&m.sandbox_id.to_le_bytes());
                put_u64(&mut payload, m.worker_id);
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.epoch.0);
                payload.extend_from_slice(&m.spec_blob.to_bytes());
                payload.extend_from_slice(&m.image_blob.to_bytes());
                put_u64(&mut payload, m.lease_deadline_ms);
                Self::MSG_START_COLD_BOOT
            }
            Self::Ready => Self::MSG_READY,
            Self::Terminate(m) => {
                put_u32(&mut payload, m.grace_ms);
                Self::MSG_TERMINATE
            }
            Self::QueryStatus => Self::MSG_QUERY_STATUS,
            Self::Status(s) => {
                payload.push(*s as u8);
                Self::MSG_STATUS
            }
            Self::Exited(rec) => {
                payload.extend_from_slice(&rec.encode()?);
                Self::MSG_EXITED
            }
            Self::Error { code, message } => {
                payload.extend_from_slice(&code.to_le_bytes());
                put_str(&mut payload, message)?;
                Self::MSG_ERROR
            }
        };

        let payload_len =
            u32::try_from(payload.len()).map_err(|_| WireError::InvalidField("payload_len"))?;
        let header = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type,
            payload_len,
            correlation_id,
        };
        let mut frame = Vec::with_capacity(FrameHeader::WIRE_LEN + payload.len());
        frame.extend_from_slice(&header.encode());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    pub fn decode_frame(bytes: &[u8]) -> Result<(FrameHeader, Self), WireError> {
        let header = FrameHeader::decode(bytes)?;
        let expected_total = FrameHeader::WIRE_LEN + header.payload_len as usize;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        let payload = &bytes[FrameHeader::WIRE_LEN..expected_total];
        let mut cur = Cursor::new(payload);
        let msg = match header.msg_type {
            Self::MSG_START_COLD_BOOT => Self::StartColdBoot(WardenStartColdBoot {
                sandbox_id: SandboxId::from_le_bytes(cur.get_array::<10>()?),
                worker_id: cur.get_u64()?,
                attempt: Attempt(cur.get_u32()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                spec_blob: BlobId::from_bytes(cur.get_array::<33>()?),
                image_blob: BlobId::from_bytes(cur.get_array::<33>()?),
                lease_deadline_ms: cur.get_u64()?,
            }),
            Self::MSG_READY => Self::Ready,
            Self::MSG_TERMINATE => Self::Terminate(WardenTerminate {
                grace_ms: cur.get_u32()?,
            }),
            Self::MSG_QUERY_STATUS => Self::QueryStatus,
            Self::MSG_STATUS => {
                let status = match cur.get_u8()? {
                    0 => WardenStatus::Idle,
                    1 => WardenStatus::Running,
                    2 => WardenStatus::Exited,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "warden_status",
                            value: v as u64,
                        });
                    }
                };
                Self::Status(status)
            }
            Self::MSG_EXITED => {
                let rec = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                Self::Exited(ExitRecord::decode(&rec)?)
            }
            Self::MSG_ERROR => Self::Error {
                code: i32::from_le_bytes(cur.get_array::<4>()?),
                message: cur.get_str("warden_error.message")?,
            },
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "warden_control.msg_type",
                    value: v as u64,
                });
            }
        };
        if cur.remaining() != 0 {
            return Err(WireError::TrailingBytes(cur.remaining()));
        }
        Ok((header, msg))
    }
}
