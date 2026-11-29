//! Versioned binary framed RPC protocol for internal control-plane services.
//!
//! Uses a distinct 4-byte frame magic (`b"RVSC"`) separate from the worker
//! protocol's `b"RVSP"` magic so `rvisor-infra-scheduler` can multiplex worker
//! connections and `rvisor-infra-api` control requests on a single TCP listener
//! by peeking or reading the leading 4 magic bytes.

use std::fmt;
use std::io::{Read, Write};

use rvisor_protocol::{
    Attempt, Digest, ExitReason, ExitRecord, HostArch, LeaderTerm, LeaseTerm, PlacementEpoch,
    PlacementRecord, SandboxCreateRequest, SandboxId, ShardId, TenantId, WireError, WorkerId,
};

use crate::log::SandboxState;

/// 4-byte magic framing internal control-plane RPC messages (`"RVSC"`).
pub const CONTROL_FRAME_MAGIC: [u8; 4] = *b"RVSC";

/// Current internal control-plane RPC protocol version.
pub const CONTROL_PROTOCOL_VERSION: u16 = 1;

/// Oldest control-plane RPC protocol version accepted by this build.
pub const MIN_SUPPORTED_CONTROL_PROTOCOL_VERSION: u16 = 1;

/// Maximum accepted frame payload size (16 MiB) when reading from a stream.
pub const MAX_CONTROL_FRAME_PAYLOAD: u32 = 16 * 1024 * 1024;

/// Returns `true` if `version` is within the supported control RPC version window.
pub const fn is_supported_control_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_CONTROL_PROTOCOL_VERSION && version <= CONTROL_PROTOCOL_VERSION
}

/// Errors produced when reading or writing framed control-plane RPC messages on a stream.
#[derive(Debug)]
pub enum RpcError {
    /// Underlying stream I/O error.
    Io(std::io::Error),
    /// Frame encoding or decoding error.
    Wire(WireError),
    /// Declared frame payload exceeded [`MAX_CONTROL_FRAME_PAYLOAD`].
    FrameTooLarge { len: u32, max: u32 },
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "control rpc io error: {e}"),
            Self::Wire(e) => write!(f, "control rpc wire error: {e}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "control rpc frame payload too large: {len} > {max}")
            }
        }
    }
}

impl std::error::Error for RpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Wire(e) => Some(e),
            Self::FrameTooLarge { .. } => None,
        }
    }
}

impl From<std::io::Error> for RpcError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WireError> for RpcError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

/// Fixed 20-byte frame header preceding every [`ControlMessage`].
///
/// Layout (little-endian):
/// - `0..4`: `CONTROL_FRAME_MAGIC` (`b"RVSC"`)
/// - `4..6`: `version: u16`
/// - `6..8`: `msg_type: u16`
/// - `8..12`: `payload_len: u32`
/// - `12..20`: `correlation_id: u64`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ControlFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl ControlFrameHeader {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = 20;

    /// Encode this header into a fixed 20-byte little-endian array.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&CONTROL_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    /// Decode a 20-byte header from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        let rest: [u8; 16] = bytes[4..20].try_into().unwrap();
        Self::decode_after_magic(magic, &rest)
    }

    /// Decode a header when the leading 4-byte magic has already been read for multiplexing.
    pub fn decode_after_magic(magic: [u8; 4], rest: &[u8; 16]) -> Result<Self, WireError> {
        if magic != CONTROL_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(rest[0..2].try_into().unwrap());
        if !is_supported_control_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        Ok(Self {
            version,
            msg_type: u16::from_le_bytes(rest[2..4].try_into().unwrap()),
            payload_len: u32::from_le_bytes(rest[4..8].try_into().unwrap()),
            correlation_id: u64::from_le_bytes(rest[8..16].try_into().unwrap()),
        })
    }
}

/// Outcome of a [`ControlMessage::TerminateSandbox`] RPC call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminateRpcStatus {
    /// Termination request was delivered to the hosting worker.
    Delivered,
    /// Sandbox had already exited before termination.
    AlreadyExited,
    /// Sandbox ID is unknown to this shard.
    NotFound,
    /// Delivery or routing failed with a diagnostic error message.
    Error(String),
}

/// Summary row returned in [`ControlMessage::ListSandboxesReply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxSummary {
    pub sandbox_id: SandboxId,
    pub tenant_id: TenantId,
    pub state: SandboxState,
    pub worker_id: WorkerId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub control_endpoint: String,
    pub exit_code: Option<i32>,
    pub exit_reason: Option<ExitReason>,
}

/// Summary row returned in [`ControlMessage::ListWorkersReply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerSummary {
    pub worker_id: WorkerId,
    pub identity: String,
    pub listen_addr: String,
    pub arch: HostArch,
    pub lease_term: LeaseTerm,
    pub total_cpu_millis: u32,
    pub free_cpu_millis: u32,
    pub total_memory_mib: u32,
    pub free_memory_mib: u32,
    pub reclaimable: bool,
    pub draining: bool,
    pub active_sandboxes: u32,
}

/// All internal control-plane RPC messages framed with [`ControlFrameHeader`] (`"RVSC"`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlMessage {
    Ping,
    Pong {
        shard_id: ShardId,
        leader_term: LeaderTerm,
    },
    SubmitCreate {
        request: SandboxCreateRequest,
        image_digest: Digest,
        wait_ready_ms: u64,
    },
    SubmitCreateReply {
        sandbox_id: SandboxId,
        deduplicated: bool,
        state: SandboxState,
        worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        control_endpoint: String,
        error: Option<String>,
    },
    TerminateSandbox {
        sandbox_id: SandboxId,
        grace_ms: u32,
    },
    TerminateSandboxReply {
        status: TerminateRpcStatus,
    },
    QuerySandbox {
        sandbox_id: SandboxId,
    },
    QuerySandboxReply {
        found: bool,
        sandbox_id: SandboxId,
        state: SandboxState,
        placement: Option<PlacementRecord>,
        control_endpoint: String,
        exit: Option<ExitRecord>,
        exit_count: u64,
    },
    ListSandboxes,
    ListSandboxesReply {
        sandboxes: Vec<SandboxSummary>,
    },
    ListWorkers,
    ListWorkersReply {
        workers: Vec<WorkerSummary>,
    },
}

impl ControlMessage {
    const MSG_PING: u16 = 1;
    const MSG_PONG: u16 = 2;
    const MSG_SUBMIT_CREATE: u16 = 3;
    const MSG_SUBMIT_CREATE_REPLY: u16 = 4;
    const MSG_TERMINATE_SANDBOX: u16 = 5;
    const MSG_TERMINATE_SANDBOX_REPLY: u16 = 6;
    const MSG_QUERY_SANDBOX: u16 = 7;
    const MSG_QUERY_SANDBOX_REPLY: u16 = 8;
    const MSG_LIST_SANDBOXES: u16 = 9;
    const MSG_LIST_SANDBOXES_REPLY: u16 = 10;
    const MSG_LIST_WORKERS: u16 = 11;
    const MSG_LIST_WORKERS_REPLY: u16 = 12;

    /// Encode this message with a versioned [`ControlFrameHeader`] into a byte vector.
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        let mut payload = Vec::new();
        let msg_type = match self {
            Self::Ping => Self::MSG_PING,
            Self::Pong {
                shard_id,
                leader_term,
            } => {
                put_u16(&mut payload, *shard_id);
                put_u64(&mut payload, leader_term.0);
                Self::MSG_PONG
            }
            Self::SubmitCreate {
                request,
                image_digest,
                wait_ready_ms,
            } => {
                payload.extend_from_slice(&request.encode()?);
                payload.extend_from_slice(image_digest);
                put_u64(&mut payload, *wait_ready_ms);
                Self::MSG_SUBMIT_CREATE
            }
            Self::SubmitCreateReply {
                sandbox_id,
                deduplicated,
                state,
                worker_id,
                attempt,
                epoch,
                control_endpoint,
                error,
            } => {
                payload.extend_from_slice(&sandbox_id.to_le_bytes());
                payload.push(u8::from(*deduplicated));
                payload.push(*state as u8);
                put_u64(&mut payload, *worker_id);
                put_u32(&mut payload, attempt.0);
                put_u64(&mut payload, epoch.0);
                put_str(&mut payload, control_endpoint)?;
                match error {
                    None => payload.push(0),
                    Some(msg) => {
                        payload.push(1);
                        put_str(&mut payload, msg)?;
                    }
                }
                Self::MSG_SUBMIT_CREATE_REPLY
            }
            Self::TerminateSandbox {
                sandbox_id,
                grace_ms,
            } => {
                payload.extend_from_slice(&sandbox_id.to_le_bytes());
                put_u32(&mut payload, *grace_ms);
                Self::MSG_TERMINATE_SANDBOX
            }
            Self::TerminateSandboxReply { status } => {
                match status {
                    TerminateRpcStatus::Delivered => payload.push(0),
                    TerminateRpcStatus::AlreadyExited => payload.push(1),
                    TerminateRpcStatus::NotFound => payload.push(2),
                    TerminateRpcStatus::Error(msg) => {
                        payload.push(3);
                        put_str(&mut payload, msg)?;
                    }
                }
                Self::MSG_TERMINATE_SANDBOX_REPLY
            }
            Self::QuerySandbox { sandbox_id } => {
                payload.extend_from_slice(&sandbox_id.to_le_bytes());
                Self::MSG_QUERY_SANDBOX
            }
            Self::QuerySandboxReply {
                found,
                sandbox_id,
                state,
                placement,
                control_endpoint,
                exit,
                exit_count,
            } => {
                payload.push(u8::from(*found));
                payload.extend_from_slice(&sandbox_id.to_le_bytes());
                payload.push(*state as u8);
                match placement {
                    None => payload.push(0),
                    Some(p) => {
                        payload.push(1);
                        payload.extend_from_slice(&p.encode()?);
                    }
                }
                put_str(&mut payload, control_endpoint)?;
                match exit {
                    None => payload.push(0),
                    Some(e) => {
                        payload.push(1);
                        payload.extend_from_slice(&e.encode()?);
                    }
                }
                put_u64(&mut payload, *exit_count);
                Self::MSG_QUERY_SANDBOX_REPLY
            }
            Self::ListSandboxes => Self::MSG_LIST_SANDBOXES,
            Self::ListSandboxesReply { sandboxes } => {
                let count = u32::try_from(sandboxes.len())
                    .map_err(|_| WireError::InvalidField("list_sandboxes.len"))?;
                put_u32(&mut payload, count);
                for s in sandboxes {
                    payload.extend_from_slice(&s.sandbox_id.to_le_bytes());
                    put_u64(&mut payload, s.tenant_id);
                    payload.push(s.state as u8);
                    put_u64(&mut payload, s.worker_id);
                    put_u32(&mut payload, s.attempt.0);
                    put_u64(&mut payload, s.epoch.0);
                    put_str(&mut payload, &s.control_endpoint)?;
                    match s.exit_code {
                        None => payload.push(0),
                        Some(code) => {
                            payload.push(1);
                            payload.extend_from_slice(&code.to_le_bytes());
                        }
                    }
                    match s.exit_reason {
                        None => payload.push(0),
                        Some(reason) => {
                            payload.push(1);
                            payload.push(reason as u8);
                        }
                    }
                }
                Self::MSG_LIST_SANDBOXES_REPLY
            }
            Self::ListWorkers => Self::MSG_LIST_WORKERS,
            Self::ListWorkersReply { workers } => {
                let count = u32::try_from(workers.len())
                    .map_err(|_| WireError::InvalidField("list_workers.len"))?;
                put_u32(&mut payload, count);
                for w in workers {
                    put_u64(&mut payload, w.worker_id);
                    put_str(&mut payload, &w.identity)?;
                    put_str(&mut payload, &w.listen_addr)?;
                    payload.push(w.arch as u8);
                    put_u64(&mut payload, w.lease_term.0);
                    put_u32(&mut payload, w.total_cpu_millis);
                    put_u32(&mut payload, w.free_cpu_millis);
                    put_u32(&mut payload, w.total_memory_mib);
                    put_u32(&mut payload, w.free_memory_mib);
                    payload.push(u8::from(w.reclaimable));
                    payload.push(u8::from(w.draining));
                    put_u32(&mut payload, w.active_sandboxes);
                }
                Self::MSG_LIST_WORKERS_REPLY
            }
        };

        let payload_len =
            u32::try_from(payload.len()).map_err(|_| WireError::InvalidField("payload_len"))?;
        let header = ControlFrameHeader {
            version: CONTROL_PROTOCOL_VERSION,
            msg_type,
            payload_len,
            correlation_id,
        };
        let mut frame = Vec::with_capacity(ControlFrameHeader::WIRE_LEN + payload.len());
        frame.extend_from_slice(&header.encode());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    /// Decode a complete frame (`ControlFrameHeader` + payload) into `(header, message)`.
    pub fn decode_frame(bytes: &[u8]) -> Result<(ControlFrameHeader, Self), WireError> {
        let header = ControlFrameHeader::decode(bytes)?;
        let expected_total = ControlFrameHeader::WIRE_LEN
            .checked_add(header.payload_len as usize)
            .ok_or(WireError::InvalidField("payload_len"))?;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        let payload = &bytes[ControlFrameHeader::WIRE_LEN..expected_total];
        let msg = Self::decode_payload(header.msg_type, payload)?;
        Ok((header, msg))
    }

    /// Decode a message body given a parsed [`ControlFrameHeader`]'s `msg_type`.
    pub fn decode_payload(msg_type: u16, payload: &[u8]) -> Result<Self, WireError> {
        let mut cur = Cursor::new(payload);
        let msg = match msg_type {
            Self::MSG_PING => Self::Ping,
            Self::MSG_PONG => Self::Pong {
                shard_id: cur.get_u16()?,
                leader_term: LeaderTerm(cur.get_u64()?),
            },
            Self::MSG_SUBMIT_CREATE => {
                let req_bytes = cur.get_array::<{ SandboxCreateRequest::WIRE_LEN }>()?;
                let request = SandboxCreateRequest::decode(&req_bytes)?;
                let image_digest = cur.get_array::<32>()?;
                let wait_ready_ms = cur.get_u64()?;
                Self::SubmitCreate {
                    request,
                    image_digest,
                    wait_ready_ms,
                }
            }
            Self::MSG_SUBMIT_CREATE_REPLY => {
                let sandbox_id =
                    SandboxId::from_le_bytes(cur.get_array::<{ SandboxId::WIRE_LEN }>()?);
                let deduplicated = cur.get_bool("submit_create_reply.deduplicated")?;
                let state = SandboxState::from_u8(cur.get_u8()?)?;
                let worker_id = cur.get_u64()?;
                let attempt = Attempt(cur.get_u32()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let control_endpoint = cur.get_str("submit_create_reply.control_endpoint")?;
                let error = match cur.get_u8()? {
                    0 => None,
                    1 => Some(cur.get_str("submit_create_reply.error")?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "submit_create_reply.error_present",
                            value: v as u64,
                        });
                    }
                };
                Self::SubmitCreateReply {
                    sandbox_id,
                    deduplicated,
                    state,
                    worker_id,
                    attempt,
                    epoch,
                    control_endpoint,
                    error,
                }
            }
            Self::MSG_TERMINATE_SANDBOX => Self::TerminateSandbox {
                sandbox_id: SandboxId::from_le_bytes(cur.get_array::<{ SandboxId::WIRE_LEN }>()?),
                grace_ms: cur.get_u32()?,
            },
            Self::MSG_TERMINATE_SANDBOX_REPLY => {
                let status = match cur.get_u8()? {
                    0 => TerminateRpcStatus::Delivered,
                    1 => TerminateRpcStatus::AlreadyExited,
                    2 => TerminateRpcStatus::NotFound,
                    3 => TerminateRpcStatus::Error(cur.get_str("terminate_reply.error")?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "terminate_reply.status",
                            value: v as u64,
                        });
                    }
                };
                Self::TerminateSandboxReply { status }
            }
            Self::MSG_QUERY_SANDBOX => Self::QuerySandbox {
                sandbox_id: SandboxId::from_le_bytes(cur.get_array::<{ SandboxId::WIRE_LEN }>()?),
            },
            Self::MSG_QUERY_SANDBOX_REPLY => {
                let found = cur.get_bool("query_sandbox_reply.found")?;
                let sandbox_id =
                    SandboxId::from_le_bytes(cur.get_array::<{ SandboxId::WIRE_LEN }>()?);
                let state = SandboxState::from_u8(cur.get_u8()?)?;
                let placement = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                        Some(PlacementRecord::decode(&p_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_sandbox_reply.placement_present",
                            value: v as u64,
                        });
                    }
                };
                let control_endpoint = cur.get_str("query_sandbox_reply.control_endpoint")?;
                let exit = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                        Some(ExitRecord::decode(&e_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_sandbox_reply.exit_present",
                            value: v as u64,
                        });
                    }
                };
                let exit_count = cur.get_u64()?;
                Self::QuerySandboxReply {
                    found,
                    sandbox_id,
                    state,
                    placement,
                    control_endpoint,
                    exit,
                    exit_count,
                }
            }
            Self::MSG_LIST_SANDBOXES => Self::ListSandboxes,
            Self::MSG_LIST_SANDBOXES_REPLY => {
                let count = cur.get_u32()? as usize;
                let mut sandboxes = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let sandbox_id =
                        SandboxId::from_le_bytes(cur.get_array::<{ SandboxId::WIRE_LEN }>()?);
                    let tenant_id = cur.get_u64()?;
                    let state = SandboxState::from_u8(cur.get_u8()?)?;
                    let worker_id = cur.get_u64()?;
                    let attempt = Attempt(cur.get_u32()?);
                    let epoch = PlacementEpoch(cur.get_u64()?);
                    let control_endpoint = cur.get_str("sandbox_summary.control_endpoint")?;
                    let exit_code = match cur.get_u8()? {
                        0 => None,
                        1 => Some(i32::from_le_bytes(cur.get_array::<4>()?)),
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "sandbox_summary.exit_code_present",
                                value: v as u64,
                            });
                        }
                    };
                    let exit_reason = match cur.get_u8()? {
                        0 => None,
                        1 => Some(decode_exit_reason(cur.get_u8()?)?),
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "sandbox_summary.exit_reason_present",
                                value: v as u64,
                            });
                        }
                    };
                    sandboxes.push(SandboxSummary {
                        sandbox_id,
                        tenant_id,
                        state,
                        worker_id,
                        attempt,
                        epoch,
                        control_endpoint,
                        exit_code,
                        exit_reason,
                    });
                }
                Self::ListSandboxesReply { sandboxes }
            }
            Self::MSG_LIST_WORKERS => Self::ListWorkers,
            Self::MSG_LIST_WORKERS_REPLY => {
                let count = cur.get_u32()? as usize;
                let mut workers = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let worker_id = cur.get_u64()?;
                    let identity = cur.get_str("worker_summary.identity")?;
                    let listen_addr = cur.get_str("worker_summary.listen_addr")?;
                    let arch = match cur.get_u8()? {
                        1 => HostArch::Arm64,
                        2 => HostArch::X86_64,
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "worker_summary.arch",
                                value: v as u64,
                            });
                        }
                    };
                    let lease_term = LeaseTerm(cur.get_u64()?);
                    let total_cpu_millis = cur.get_u32()?;
                    let free_cpu_millis = cur.get_u32()?;
                    let total_memory_mib = cur.get_u32()?;
                    let free_memory_mib = cur.get_u32()?;
                    let reclaimable = cur.get_bool("worker_summary.reclaimable")?;
                    let draining = cur.get_bool("worker_summary.draining")?;
                    let active_sandboxes = cur.get_u32()?;
                    workers.push(WorkerSummary {
                        worker_id,
                        identity,
                        listen_addr,
                        arch,
                        lease_term,
                        total_cpu_millis,
                        free_cpu_millis,
                        total_memory_mib,
                        free_memory_mib,
                        reclaimable,
                        draining,
                        active_sandboxes,
                    });
                }
                Self::ListWorkersReply { workers }
            }
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "control_frame_header.msg_type",
                    value: v as u64,
                });
            }
        };

        if cur.remaining() != 0 {
            return Err(WireError::TrailingBytes(cur.remaining()));
        }
        Ok(msg)
    }
}

/// Encode and write one framed [`ControlMessage`] to `writer`, then flush.
pub fn write_control_frame<W: Write>(
    writer: &mut W,
    correlation_id: u64,
    msg: &ControlMessage,
) -> Result<(), RpcError> {
    let bytes = msg.encode_frame(correlation_id)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Read one complete framed [`ControlMessage`] from `reader`.
pub fn read_control_frame<R: Read>(
    reader: &mut R,
) -> Result<(ControlFrameHeader, ControlMessage), RpcError> {
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    read_frame_after_magic(reader, magic)
}

/// Read the remainder of a framed [`ControlMessage`] after the leading 4 magic bytes
/// have already been read (for multiplexing `"RVSC"` alongside `"RVSP"` on one socket).
pub fn read_frame_after_magic<R: Read>(
    reader: &mut R,
    magic: [u8; 4],
) -> Result<(ControlFrameHeader, ControlMessage), RpcError> {
    if magic != CONTROL_FRAME_MAGIC {
        return Err(RpcError::Wire(WireError::InvalidMagic(magic)));
    }
    let mut rest = [0u8; 16];
    reader.read_exact(&mut rest)?;
    let header = ControlFrameHeader::decode_after_magic(magic, &rest)?;
    if header.payload_len > MAX_CONTROL_FRAME_PAYLOAD {
        return Err(RpcError::FrameTooLarge {
            len: header.payload_len,
            max: MAX_CONTROL_FRAME_PAYLOAD,
        });
    }
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        reader.read_exact(&mut payload)?;
    }
    let msg = ControlMessage::decode_payload(header.msg_type, &payload)?;
    Ok((header, msg))
}

fn decode_exit_reason(v: u8) -> Result<ExitReason, WireError> {
    match v {
        0 => Ok(ExitReason::Exited),
        1 => Ok(ExitReason::Signaled),
        2 => Ok(ExitReason::Moved),
        3 => Ok(ExitReason::Killed),
        4 => Ok(ExitReason::Failed),
        other => Err(WireError::InvalidDiscriminant {
            field: "sandbox_summary.exit_reason",
            value: other as u64,
        }),
    }
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) -> Result<(), WireError> {
    let len = u16::try_from(s.len()).map_err(|_| WireError::InvalidField("string_len"))?;
    put_u16(out, len);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn get_slice(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(len).ok_or(WireError::BufferTooShort {
            expected: usize::MAX,
            actual: self.buf.len(),
        })?;
        if end > self.buf.len() {
            return Err(WireError::BufferTooShort {
                expected: end,
                actual: self.buf.len(),
            });
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let s = self.get_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.get_array::<1>()?[0])
    }

    fn get_bool(&mut self, field: &'static str) -> Result<bool, WireError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: v as u64,
            }),
        }
    }

    fn get_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_str(&mut self, field: &'static str) -> Result<String, WireError> {
        let len = self.get_u16()? as usize;
        let bytes = self.get_slice(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|_| WireError::InvalidField(field))
    }
}
