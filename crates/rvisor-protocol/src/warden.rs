//! Minimal versioned control-socket wire messages between `rvisor-worker` and
//! `rvisor-warden`.
//!
//! A warden binds one listening Unix socket and never connects out; the worker
//! connects to it and speaks these framed messages using [`FrameHeader`].

use crate::ids::{Attempt, BlobId, JobId, PlacementEpoch, WorkerId};
use crate::records::ExitRecord;
use crate::worker::{
    Cursor, FrameHeader, SnapshotMode, SnapshotParts, SpawnMode, put_str, put_u16, put_u32, put_u64,
};
use crate::{DEFAULT_FRAME_VERSION, MAX_FRAME_PAYLOAD_LEN, WireError, is_supported_version};
use crate::{WardenExec, WardenExecResult};

/// Maximum UTF-8 byte length of each string field in [`WardenControlMessage::AgentInfo`].
pub const MAX_AGENT_INFO_STRING_LEN: usize = 128;

/// Maximum permitted quiesce timeout in milliseconds (`5 min`) for
/// [`WardenControlMessage::Quiesce`].
pub const MAX_QUIESCE_TIMEOUT_MS: u64 = 300_000;

/// What the host tells the Vivid guest agent has happened to its machine. Each one ends a
/// quiesce; only the first two are news for the guest's applications.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LifecycleEvent {
    /// The machine was restored from a snapshot and is the job it was.
    Resumed = 0,
    /// The machine was restored from a snapshot as a new job.
    Cloned = 1,
    /// Nothing was restored: the machine that was asked to quiesce runs on as itself, after a
    /// snapshot it survives (a fork's parent) or one that was given up. No application event.
    Continued = 2,
}

/// Cold-boot start instruction sent from the worker to a newly spawned warden.
///
/// Cold boot names only the spec index blob; the warden resolves the image data
/// blob from the spec index envelope without the scheduler reading blobs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenStartColdBoot {
    pub job_id: JobId,
    pub worker_id: WorkerId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub spec_blob: BlobId,
    /// Monotonic lease fence deadline relative to receipt, in milliseconds.
    pub lease_deadline_ms: u64,
}

/// Added in wire protocol v2: start by restoring a snapshot manifest.
///
/// `Resume` keeps the manifest's own `job_id`; `Clone` names the clone's new `job_id`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenStartFromManifest {
    pub job_id: JobId,
    pub worker_id: WorkerId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub manifest: BlobId,
    /// Spec index blob, or `BlobId::ZERO` when none.
    pub spec_blob: BlobId,
    pub mode: SpawnMode,
    /// Monotonic lease fence deadline relative to receipt, in milliseconds.
    pub lease_deadline_ms: u64,
}

/// Added in wire protocol v2: take a live snapshot of the running sandbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenSnapshot {
    pub epoch: PlacementEpoch,
    pub mode: SnapshotMode,
    pub parts: SnapshotParts,
}

/// Added in wire protocol v2: answer to [`WardenSnapshot`] naming the committed manifest.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenSnapshotCommitted {
    pub manifest: BlobId,
    pub captured_parts: SnapshotParts,
    pub bytes_written: u64,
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
    Exec(WardenExec),
    ExecResult(WardenExecResult),
    /// Optional client handshake negotiating the wire protocol version.
    Hello {
        min_protocol_version: u16,
        max_protocol_version: u16,
    },
    /// Server reply to [`Self::Hello`] naming the negotiated wire protocol version.
    HelloAck {
        negotiated_protocol_version: u16,
    },
    StartColdBoot(WardenStartColdBoot),
    Ready,
    Terminate(WardenTerminate),
    QueryStatus,
    Status(WardenStatus),
    Exited(ExitRecord),
    Error {
        code: i32,
        message: String,
    },
    /// Added in wire protocol v2: extend the warden's monotonic lease fence by
    /// `lease_deadline_ms` from receipt (never shortening an existing longer deadline).
    RenewLease {
        lease_deadline_ms: u64,
    },
    /// Added in wire protocol v2: warden acknowledgement of [`Self::RenewLease`].
    RenewLeaseAck,
    /// Added in wire protocol v2.
    StartFromManifest(WardenStartFromManifest),
    /// Added in wire protocol v2; failures are answered with [`Self::Error`].
    Snapshot(WardenSnapshot),
    /// Added in wire protocol v2.
    SnapshotCommitted(WardenSnapshotCommitted),
    /// Update the guest console terminal window size.
    ConsoleResize {
        rows: u16,
        cols: u16,
    },
    /// Unsolicited server-to-client notification sent once when the guest first declares
    /// application readiness via `/run/rvisor/ready`.
    ///
    /// Sent with `correlation_id = 0` to every connected client and
    /// replayed once to clients that connect later (after `HelloAck` or `Status(Running)`).
    /// Always ordered after `Ready` and never sent after `Exited`.
    GuestReady,
    /// Vivid guest agent: agent-to-host metadata sent
    /// once, unsolicited (`correlation_id = 0`), immediately after the agent's `HelloAck`. A
    /// host does not wait for it: an agent built before this message sends none.
    ///
    /// Each string field is bounded to at most [`MAX_AGENT_INFO_STRING_LEN`] UTF-8 bytes.
    AgentInfo {
        agent_version: String,
        guest_os: String,
        guest_arch: String,
    },
    /// Vivid guest agent: host-to-agent request to
    /// flush and quiesce the guest before a VM snapshot pause.
    ///
    /// `operation_id` is the host's name for the snapshot operation: non-zero, and never used
    /// again for another operation on this machine or a machine restored from it (a random
    /// value will do). `timeout_ms` must be in `1..=MAX_QUIESCE_TIMEOUT_MS`.
    ///
    /// The guest stays quiesced for `operation_id` until a [`Self::Lifecycle`] ends it. A
    /// repeat of the request it is quiesced for is acknowledged again and does nothing more;
    /// a request for another operation is refused until then.
    Quiesce {
        operation_id: u64,
        timeout_ms: u64,
    },
    /// Vivid guest agent: agent-to-host acknowledgement
    /// of [`Self::Quiesce`] under the request's correlation id, written as the last frame
    /// before a pause. Refusals use [`Self::Error`] under the same correlation id.
    Quiesced,
    /// Vivid guest agent: host-to-agent notification that ends a quiesce. The agent answers
    /// every one with [`Self::LifecycleAck`], whether or not it had anything left to do, so
    /// the host may repeat one whose answer it lost.
    ///
    /// [`LifecycleEvent::Continued`] names the [`Self::Quiesce`] it releases in `operation_id`.
    /// The agent releases the guest only while it is quiesced for exactly that operation, so
    /// a release that arrives late cannot undo a later quiesce. It leaves the clock alone and
    /// tells applications nothing; `wall_time_unix_ns` is not read.
    ///
    /// [`LifecycleEvent::Resumed`] and [`LifecycleEvent::Cloned`] follow a restore, and
    /// `operation_id` is the host's name for that restore, under the rule
    /// [`Self::Quiesce`] gives. The agent releases whatever quiesce the snapshot was taken
    /// in, sets the guest's wall clock to `wall_time_unix_ns` (host time in nanoseconds since
    /// the Unix epoch), and tells applications once: a repeat with the `operation_id` it
    /// last acted on does nothing.
    Lifecycle {
        event: LifecycleEvent,
        operation_id: u64,
        wall_time_unix_ns: u64,
    },
    /// Vivid guest agent: agent-to-host acknowledgement
    /// of [`Self::Lifecycle`] under the request's correlation id after acting on the event.
    LifecycleAck,
}

impl WardenControlMessage {
    const MSG_EXEC: u16 = 115;
    const MSG_EXEC_RESULT: u16 = 116;
    const MSG_HELLO: u16 = 100;
    const MSG_START_COLD_BOOT: u16 = 101;
    const MSG_READY: u16 = 102;
    const MSG_TERMINATE: u16 = 103;
    const MSG_QUERY_STATUS: u16 = 104;
    const MSG_STATUS: u16 = 105;
    const MSG_EXITED: u16 = 106;
    const MSG_ERROR: u16 = 107;
    const MSG_HELLO_ACK: u16 = 108;
    const MSG_RENEW_LEASE: u16 = 109;
    const MSG_RENEW_LEASE_ACK: u16 = 110;
    const MSG_START_FROM_MANIFEST: u16 = 111;
    const MSG_SNAPSHOT: u16 = 112;
    const MSG_SNAPSHOT_COMMITTED: u16 = 113;
    const MSG_CONSOLE_RESIZE: u16 = 114;
    const MSG_GUEST_READY: u16 = 117;
    const MSG_AGENT_INFO: u16 = 118;
    const MSG_QUIESCE: u16 = 119;
    const MSG_QUIESCED: u16 = 120;
    const MSG_LIFECYCLE: u16 = 121;
    const MSG_LIFECYCLE_ACK: u16 = 122;

    /// Encode this message at [`DEFAULT_FRAME_VERSION`].
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        self.encode_frame_with_version(DEFAULT_FRAME_VERSION, correlation_id)
    }

    /// Encode this message at an explicit supported wire protocol `version`.
    pub fn encode_frame_with_version(
        &self,
        version: u16,
        correlation_id: u64,
    ) -> Result<Vec<u8>, WireError> {
        if !is_supported_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut payload = Vec::new();
        let msg_type = match self {
            Self::Hello {
                min_protocol_version,
                max_protocol_version,
            } => {
                put_u16(&mut payload, *min_protocol_version);
                put_u16(&mut payload, *max_protocol_version);
                Self::MSG_HELLO
            }
            Self::HelloAck {
                negotiated_protocol_version,
            } => {
                put_u16(&mut payload, *negotiated_protocol_version);
                Self::MSG_HELLO_ACK
            }
            Self::StartColdBoot(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.worker_id);
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.epoch.0);
                payload.extend_from_slice(&m.spec_blob.to_bytes());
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
            Self::RenewLease { lease_deadline_ms } => {
                put_u64(&mut payload, *lease_deadline_ms);
                Self::MSG_RENEW_LEASE
            }
            Self::RenewLeaseAck => Self::MSG_RENEW_LEASE_ACK,
            Self::StartFromManifest(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.worker_id);
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.epoch.0);
                payload.extend_from_slice(&m.manifest.to_bytes());
                payload.extend_from_slice(&m.spec_blob.to_bytes());
                payload.push(m.mode as u8);
                put_u64(&mut payload, m.lease_deadline_ms);
                Self::MSG_START_FROM_MANIFEST
            }
            Self::Snapshot(m) => {
                let parts = m.parts.validate_for_field("warden_snapshot.parts")?;
                put_u64(&mut payload, m.epoch.0);
                payload.push(m.mode as u8);
                payload.push(parts.0);
                Self::MSG_SNAPSHOT
            }
            Self::SnapshotCommitted(m) => {
                let parts = m
                    .captured_parts
                    .validate_for_field("warden_snapshot_committed.captured_parts")?;
                payload.extend_from_slice(&m.manifest.to_bytes());
                payload.push(parts.0);
                put_u64(&mut payload, m.bytes_written);
                Self::MSG_SNAPSHOT_COMMITTED
            }
            Self::Exec(cmd) => {
                cmd.encode(&mut payload)?;
                Self::MSG_EXEC
            }
            Self::ExecResult(r) => {
                r.encode(&mut payload)?;
                Self::MSG_EXEC_RESULT
            }
            Self::ConsoleResize { rows, cols } => {
                put_u16(&mut payload, *rows);
                put_u16(&mut payload, *cols);
                Self::MSG_CONSOLE_RESIZE
            }
            Self::GuestReady => Self::MSG_GUEST_READY,
            Self::AgentInfo {
                agent_version,
                guest_os,
                guest_arch,
            } => {
                put_bounded_str(
                    &mut payload,
                    agent_version,
                    MAX_AGENT_INFO_STRING_LEN,
                    "agent_info.agent_version",
                )?;
                put_bounded_str(
                    &mut payload,
                    guest_os,
                    MAX_AGENT_INFO_STRING_LEN,
                    "agent_info.guest_os",
                )?;
                put_bounded_str(
                    &mut payload,
                    guest_arch,
                    MAX_AGENT_INFO_STRING_LEN,
                    "agent_info.guest_arch",
                )?;
                Self::MSG_AGENT_INFO
            }
            Self::Quiesce {
                operation_id,
                timeout_ms,
            } => {
                check_quiesce(*operation_id, *timeout_ms)?;
                put_u64(&mut payload, *operation_id);
                put_u64(&mut payload, *timeout_ms);
                Self::MSG_QUIESCE
            }
            Self::Quiesced => Self::MSG_QUIESCED,
            Self::Lifecycle {
                event,
                operation_id,
                wall_time_unix_ns,
            } => {
                check_operation_id(*operation_id, "lifecycle.operation_id")?;
                payload.push(*event as u8);
                put_u64(&mut payload, *operation_id);
                put_u64(&mut payload, *wall_time_unix_ns);
                Self::MSG_LIFECYCLE
            }
            Self::LifecycleAck => Self::MSG_LIFECYCLE_ACK,
        };

        let payload_len =
            u32::try_from(payload.len()).map_err(|_| WireError::InvalidField("payload_len"))?;
        if payload_len > MAX_FRAME_PAYLOAD_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_FRAME_PAYLOAD_LEN,
            });
        }
        let header = FrameHeader {
            version,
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
        let msg = Self::decode_payload(header.version, header.msg_type, payload)?;
        Ok((header, msg))
    }

    /// Decode a message body given a parsed [`FrameHeader`]'s wire `version` and `msg_type`.
    pub fn decode_payload(version: u16, msg_type: u16, payload: &[u8]) -> Result<Self, WireError> {
        if !is_supported_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut cur = Cursor::new(payload);
        let msg = match msg_type {
            Self::MSG_HELLO => Self::Hello {
                min_protocol_version: cur.get_u16()?,
                max_protocol_version: cur.get_u16()?,
            },
            Self::MSG_HELLO_ACK => Self::HelloAck {
                negotiated_protocol_version: cur.get_u16()?,
            },
            Self::MSG_START_COLD_BOOT => Self::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                worker_id: cur.get_u64()?,
                attempt: Attempt(cur.get_u32()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                spec_blob: BlobId::from_bytes(cur.get_array::<33>()?),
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
            Self::MSG_RENEW_LEASE => Self::RenewLease {
                lease_deadline_ms: cur.get_u64()?,
            },
            Self::MSG_RENEW_LEASE_ACK => Self::RenewLeaseAck,
            Self::MSG_START_FROM_MANIFEST => Self::StartFromManifest(WardenStartFromManifest {
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                worker_id: cur.get_u64()?,
                attempt: Attempt(cur.get_u32()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                manifest: BlobId::from_bytes(cur.get_array::<33>()?),
                spec_blob: BlobId::from_bytes(cur.get_array::<33>()?),
                mode: match cur.get_u8()? {
                    0 => SpawnMode::Resume,
                    1 => SpawnMode::Clone,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "warden_start_from_manifest.mode",
                            value: v as u64,
                        });
                    }
                },
                lease_deadline_ms: cur.get_u64()?,
            }),
            Self::MSG_SNAPSHOT => Self::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(cur.get_u64()?),
                mode: match cur.get_u8()? {
                    0 => SnapshotMode::Fork,
                    1 => SnapshotMode::Stop,
                    2 => SnapshotMode::Pass,
                    3 => SnapshotMode::Move,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "warden_snapshot.mode",
                            value: v as u64,
                        });
                    }
                },
                parts: SnapshotParts(cur.get_u8()?).validate_for_field("warden_snapshot.parts")?,
            }),
            Self::MSG_SNAPSHOT_COMMITTED => Self::SnapshotCommitted(WardenSnapshotCommitted {
                manifest: BlobId::from_bytes(cur.get_array::<33>()?),
                captured_parts: SnapshotParts(cur.get_u8()?)
                    .validate_for_field("warden_snapshot_committed.captured_parts")?,
                bytes_written: cur.get_u64()?,
            }),
            Self::MSG_EXEC => Self::Exec(WardenExec::decode(&mut cur)?),
            Self::MSG_EXEC_RESULT => Self::ExecResult(WardenExecResult::decode(&mut cur)?),
            Self::MSG_CONSOLE_RESIZE => Self::ConsoleResize {
                rows: cur.get_u16()?,
                cols: cur.get_u16()?,
            },
            Self::MSG_GUEST_READY => Self::GuestReady,
            Self::MSG_AGENT_INFO => Self::AgentInfo {
                agent_version: get_bounded_str(
                    &mut cur,
                    MAX_AGENT_INFO_STRING_LEN,
                    "agent_info.agent_version",
                )?,
                guest_os: get_bounded_str(
                    &mut cur,
                    MAX_AGENT_INFO_STRING_LEN,
                    "agent_info.guest_os",
                )?,
                guest_arch: get_bounded_str(
                    &mut cur,
                    MAX_AGENT_INFO_STRING_LEN,
                    "agent_info.guest_arch",
                )?,
            },
            Self::MSG_QUIESCE => {
                let operation_id = cur.get_u64()?;
                let timeout_ms = cur.get_u64()?;
                check_quiesce(operation_id, timeout_ms)?;
                Self::Quiesce {
                    operation_id,
                    timeout_ms,
                }
            }
            Self::MSG_QUIESCED => Self::Quiesced,
            Self::MSG_LIFECYCLE => {
                let event = match cur.get_u8()? {
                    0 => LifecycleEvent::Resumed,
                    1 => LifecycleEvent::Cloned,
                    2 => LifecycleEvent::Continued,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "lifecycle.event",
                            value: u64::from(v),
                        });
                    }
                };
                let operation_id = cur.get_u64()?;
                check_operation_id(operation_id, "lifecycle.operation_id")?;
                let wall_time_unix_ns = cur.get_u64()?;
                Self::Lifecycle {
                    event,
                    operation_id,
                    wall_time_unix_ns,
                }
            }
            Self::MSG_LIFECYCLE_ACK => Self::LifecycleAck,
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
        Ok(msg)
    }
}

fn check_operation_id(operation_id: u64, field: &'static str) -> Result<(), WireError> {
    if operation_id == 0 {
        return Err(WireError::InvalidField(field));
    }
    Ok(())
}

fn check_quiesce(operation_id: u64, timeout_ms: u64) -> Result<(), WireError> {
    check_operation_id(operation_id, "quiesce.operation_id")?;
    if !(1..=MAX_QUIESCE_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(WireError::InvalidField("quiesce.timeout_ms"));
    }
    Ok(())
}

fn put_bounded_str(
    out: &mut Vec<u8>,
    s: &str,
    max_len: usize,
    field: &'static str,
) -> Result<(), WireError> {
    if s.len() > max_len {
        return Err(WireError::InvalidField(field));
    }
    put_str(out, s)
}

fn get_bounded_str(
    cur: &mut Cursor<'_>,
    max_len: usize,
    field: &'static str,
) -> Result<String, WireError> {
    let len = cur.get_u16()? as usize;
    if len > max_len {
        return Err(WireError::InvalidField(field));
    }
    std::str::from_utf8(cur.get_slice(len)?)
        .map(ToOwned::to_owned)
        .map_err(|_| WireError::InvalidField(field))
}
