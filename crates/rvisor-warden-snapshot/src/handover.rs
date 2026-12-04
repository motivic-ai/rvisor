#![forbid(unsafe_code)]

//! Live warden blue-green handover protocol, envelope codec, strict single-commit
//! state machine, crash-injection hooks, and multi-version schema-upgrade loader
//! (`rvisor-warden-snapshot`, M8 Roadmap Step 10, U1–U4).
//!
//! # Protocol Overview (U1–U4)
//!
//! A live blue-green handover transfers a running sandbox from an older warden
//! (**Blue**) to a newer warden (**Green**) on the same host with a single atomic
//! ownership transition:
//!
//! 1. **U1 — Handover Envelope & `SCM_RIGHTS` Transport**:
//!    - Framed binary messages with magic `"RVHO"`, protocol version `1`, and
//!      explicit build/schema/job/placement/handover metadata.
//!    - Carries descriptors for table images (name, schema epoch, schema digest,
//!      byte length, FD index), extent/snapshot payloads (zero-copy memfd /
//!      anonymous file FDs), and external FDs (console pipes, switch NIC, pager,
//!      volume sockets), all indexed strictly 1:1 into the accompanying FD batch.
//!    - Abstracted behind [`HandoverTransport`] so unit/protocol tests run
//!      deterministically in memory ([`InMemoryHandoverTransport`]) while Linux
//!      production uses safe `rustix::net` Unix-socket `SCM_RIGHTS`.
//! 2. **U2 — Strict Single-Commit State Machine**:
//!    - `Idle -> Preparing -> Prepared -> Transferring -> AwaitingReady -> Ready -> CommitSent -> Committed -> BlueExited`.
//!    - Any error, schema rejection, stale `placement_epoch` / revoked [`PlacementEpochFence`],
//!      or disconnect strictly **before** Blue sends `Commit` transitions Blue to
//!      `RolledBack` and thaws/resumes the guest on Blue with zero data loss;
//!      Green **never** resumes without receiving `Commit`.
//!    - Once Blue sends `Commit`, ownership belongs to Green: Blue **must not**
//!      thaw or resume the guest even if `CommitAck` is lost or fails.
//! 3. **U3 — Crash Injection at Every Boundary**:
//!    - [`CrashPoint`] and [`CrashInjector`] instrument every Blue and Green phase
//!      boundary so tests can prove zero split-brain across all 11 crash points.
//! 4. **U4 — Multi-Version Schema-Upgrade Loader**:
//!    - [`load_handover_tables`] validates each transferred table image's byte
//!      length, schema epoch, and [`table_schema_digest`], resolves single- or
//!      multi-hop upgrades (`v1 -> v2 -> v3`) via [`SchemaRegistry`], and restores
//!      the upgraded tables into Green's [`SnapshotTableTarget`]s before Green
//!      sends `Ready`. Any mismatch or missing hop causes Green to send `Reject`,
//!      triggering clean Blue rollback.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, mpsc};

use rvisor_blob::BlobId;
use rvisor_kernel_table::{TableSchemaUpgrade, TableSnapshotInfo, inspect_snapshot};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::error::SnapshotError;
use crate::restore::SnapshotTableTarget;
use crate::schema::{SchemaRegistry, table_schema_digest};

/// Binary magic header for all handover wire frames (`"RVHO"`).
pub const HANDOVER_MAGIC: [u8; 4] = *b"RVHO";

/// Current wire protocol version for handover frames.
pub const HANDOVER_PROTOCOL_VERSION: u16 = 1;

/// Maximum serialized byte length of a single handover control/envelope frame (4 MiB).
pub const MAX_HANDOVER_ENVELOPE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of file descriptors permitted in a single handover FD batch.
pub const MAX_HANDOVER_FDS: usize = 256;

/// Maximum number of table image descriptors in one handover envelope.
pub const MAX_TABLE_DESCRIPTORS: usize = 64;

/// Maximum number of extent/snapshot payload descriptors in one handover envelope.
pub const MAX_EXTENT_DESCRIPTORS: usize = 256;

/// Maximum number of external FD descriptors in one handover envelope.
pub const MAX_EXTERNAL_FDS: usize = 128;

/// Maximum inline payload bytes carried directly inside a handover envelope (2 MiB).
pub const MAX_INLINE_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Maximum UTF-8 byte length for descriptor labels / table names / reject reasons.
const MAX_LABEL_BYTES: usize = 4096;

// ===========================================================================
// Error Type
// ===========================================================================

/// Structured error type for M8 live warden blue-green handover operations.
#[derive(Debug)]
pub enum HandoverError {
    /// Wire framing or codec validation failed (bad magic, version, truncation, bounds).
    Protocol(String),
    /// Envelope validation failed (duplicate FD index, mismatched FD count, etc.).
    InvalidEnvelope(String),
    /// Underlying transport I/O or peer disconnect error.
    Transport(String),
    /// Illegal state machine transition attempted.
    InvalidTransition {
        from: HandoverPhase,
        to: HandoverPhase,
    },
    /// Monotonic placement epoch or lease fence check failed.
    StalePlacementEpoch {
        expected_min: PlacementEpoch,
        actual: PlacementEpoch,
    },
    /// Placement-epoch fence is no longer active/held at commit time.
    PlacementEpochFenceRevoked,
    /// Handover ID mismatch on `Ready`, `Commit`, or `CommitAck`.
    HandoverIdMismatch { expected: u64, actual: u64 },
    /// Green build is older than `min_compatible_build`.
    IncompatibleBuild { required: u32, current: u32 },
    /// Table schema digest or epoch did not match the transferred image.
    SchemaDigestMismatch {
        table_name: String,
        expected: u64,
        actual: u64,
    },
    /// Table schema epoch in descriptor did not match the image header.
    SchemaEpochMismatch {
        table_name: String,
        expected: u32,
        actual: u32,
    },
    /// Transferred table image byte length did not match descriptor `byte_len`.
    PayloadLengthMismatch {
        label: String,
        expected: u64,
        actual: usize,
    },
    /// Green explicitly rejected the handover before `Ready`.
    RejectedByPeer(String),
    /// Blue explicitly aborted the handover before `Commit`.
    AbortedByPeer(String),
    /// Snapshot or schema-upgrade subsystem error.
    Snapshot(SnapshotError),
    /// Prepare, restore, or callback failure.
    Callback(String),
    /// Deterministic crash injected via [`CrashInjector`].
    InjectedCrash(CrashPoint),
}

impl From<SnapshotError> for HandoverError {
    fn from(err: SnapshotError) -> Self {
        Self::Snapshot(err)
    }
}

impl fmt::Display for HandoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(msg) => write!(f, "handover protocol error: {msg}"),
            Self::InvalidEnvelope(msg) => write!(f, "invalid handover envelope: {msg}"),
            Self::Transport(msg) => write!(f, "handover transport error: {msg}"),
            Self::InvalidTransition { from, to } => {
                write!(f, "illegal handover phase transition: {from:?} -> {to:?}")
            }
            Self::StalePlacementEpoch {
                expected_min,
                actual,
            } => write!(
                f,
                "stale placement epoch: got {}, minimum required is {}",
                actual.0, expected_min.0
            ),
            Self::PlacementEpochFenceRevoked => {
                write!(f, "handover placement-epoch fence has been revoked")
            }
            Self::HandoverIdMismatch { expected, actual } => {
                write!(f, "handover_id mismatch: expected {expected}, got {actual}")
            }
            Self::IncompatibleBuild { required, current } => write!(
                f,
                "handover requires minimum warden build {required}, but Green build is {current}"
            ),
            Self::SchemaDigestMismatch {
                table_name,
                expected,
                actual,
            } => write!(
                f,
                "schema digest mismatch for table `{table_name}`: expected {expected:#x}, got {actual:#x}"
            ),
            Self::SchemaEpochMismatch {
                table_name,
                expected,
                actual,
            } => write!(
                f,
                "schema epoch mismatch for table `{table_name}`: expected {expected}, got {actual}"
            ),
            Self::PayloadLengthMismatch {
                label,
                expected,
                actual,
            } => write!(
                f,
                "payload length mismatch for `{label}`: descriptor declares {expected} bytes, got {actual}"
            ),
            Self::RejectedByPeer(reason) => write!(f, "handover rejected by Green: {reason}"),
            Self::AbortedByPeer(reason) => write!(f, "handover aborted by Blue: {reason}"),
            Self::Snapshot(err) => write!(f, "handover snapshot/schema error: {err}"),
            Self::Callback(msg) => write!(f, "handover callback error: {msg}"),
            Self::InjectedCrash(point) => write!(f, "injected handover crash at {point:?}"),
        }
    }
}

impl std::error::Error for HandoverError {}

// ===========================================================================
// U1: Envelope, Descriptors, Wire Messages, and Transport Trait
// ===========================================================================

/// Compatibility and identity metadata carried in every [`HandoverEnvelope`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverMetadata {
    /// Sender (Blue) warden build identifier.
    pub build_id: u32,
    /// Minimum warden build required on Green to accept this handover.
    pub min_compatible_build: u32,
    /// Overall kernel schema epoch of the sender.
    pub schema_epoch: u32,
    /// Sandbox/job identifier being handed over.
    pub job_id: JobId,
    /// Monotonic placement epoch fenced by the control plane / worker lease.
    pub placement_epoch: PlacementEpoch,
    /// Unique non-zero identifier for this handover attempt.
    pub handover_id: u64,
}

/// Descriptor for one kernel table image transferred via an accompanying FD.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableImageDescriptor {
    /// Logical table name (e.g. `"Task"`, `"ThreadGroup"`, `"AddressSpace"`).
    pub table_name: String,
    /// Persisted schema epoch of the table image.
    pub schema_epoch: u32,
    /// Deterministic 64-bit FNV-1a digest from [`table_schema_digest`].
    pub schema_digest: u64,
    /// Exact byte length of the table image in the backing FD.
    pub byte_len: u64,
    /// Zero-based index into the `SCM_RIGHTS` FD batch.
    pub fd_index: u32,
}

/// Descriptor for a zero-copy extent/snapshot payload backed by a transferred FD.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtentPayloadDescriptor {
    /// Logical object ID (e.g. address space ID or `0` for a snapshot bundle).
    pub object_id: u64,
    /// Human-readable label (e.g. `"snapshot_bundle"`, `"extent_slab_0"`).
    pub label: String,
    /// Exact byte length of the payload in the backing FD.
    pub byte_len: u64,
    /// Zero-based index into the `SCM_RIGHTS` FD batch.
    pub fd_index: u32,
    /// Optional SHA-256 integrity digest of the payload bytes.
    pub sha256: Option<[u8; 32]>,
}

/// Logical category of an external host file descriptor transferred to Green.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ExternalFdKind {
    ConsoleStdin = 1,
    ConsoleStdout = 2,
    ConsoleStderr = 3,
    SwitchNic = 4,
    PagerSocket = 5,
    VolumeSocket = 6,
    CustomPipe = 7,
}

impl ExternalFdKind {
    fn from_u8(v: u8) -> Result<Self, HandoverError> {
        match v {
            1 => Ok(Self::ConsoleStdin),
            2 => Ok(Self::ConsoleStdout),
            3 => Ok(Self::ConsoleStderr),
            4 => Ok(Self::SwitchNic),
            5 => Ok(Self::PagerSocket),
            6 => Ok(Self::VolumeSocket),
            7 => Ok(Self::CustomPipe),
            other => Err(HandoverError::Protocol(format!(
                "unknown ExternalFdKind tag {other}"
            ))),
        }
    }
}

/// Descriptor for one external host file descriptor (console pipe, NIC, pager, etc.).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExternalFdDescriptor {
    /// Kind of external resource.
    pub kind: ExternalFdKind,
    /// Logical identifier (e.g. guest FD number or NIC index).
    pub logical_id: u32,
    /// Human-readable label.
    pub label: String,
    /// Zero-based index into the `SCM_RIGHTS` FD batch.
    pub fd_index: u32,
}

/// Top-level handover envelope describing all state and FDs transferred from Blue to Green.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverEnvelope {
    /// Build, schema, job, placement epoch, and handover identity metadata.
    pub metadata: HandoverMetadata,
    /// Table image descriptors (each referencing one FD in the batch).
    pub tables: Vec<TableImageDescriptor>,
    /// Extent/snapshot payload descriptors (each referencing one FD in the batch).
    pub extents: Vec<ExtentPayloadDescriptor>,
    /// External host FD descriptors (console, NIC, pager, pipes, etc.).
    pub external_fds: Vec<ExternalFdDescriptor>,
    /// Optional content-addressed snapshot manifest `BlobId` if committed to a store.
    pub manifest_id: Option<BlobId>,
    /// Optional small inline payload (e.g. serialized `SnapshotManifest` or metadata).
    pub inline_payload: Vec<u8>,
    /// Exact number of FDs expected in the accompanying `SCM_RIGHTS` batch.
    pub expected_fd_count: u32,
}

impl HandoverEnvelope {
    /// Strictly validate envelope structure, descriptor bounds, FD count match,
    /// uniqueness of FD indices, and 1:1 coverage of the FD batch.
    pub fn validate(&self, actual_fd_count: usize) -> Result<(), HandoverError> {
        if self.metadata.handover_id == 0 {
            return Err(HandoverError::InvalidEnvelope(
                "handover_id must be non-zero".into(),
            ));
        }
        if self.tables.len() > MAX_TABLE_DESCRIPTORS {
            return Err(HandoverError::InvalidEnvelope(format!(
                "too many table descriptors: {} > {MAX_TABLE_DESCRIPTORS}",
                self.tables.len()
            )));
        }
        if self.extents.len() > MAX_EXTENT_DESCRIPTORS {
            return Err(HandoverError::InvalidEnvelope(format!(
                "too many extent descriptors: {} > {MAX_EXTENT_DESCRIPTORS}",
                self.extents.len()
            )));
        }
        if self.external_fds.len() > MAX_EXTERNAL_FDS {
            return Err(HandoverError::InvalidEnvelope(format!(
                "too many external FD descriptors: {} > {MAX_EXTERNAL_FDS}",
                self.external_fds.len()
            )));
        }
        if self.inline_payload.len() > MAX_INLINE_PAYLOAD_BYTES {
            return Err(HandoverError::InvalidEnvelope(format!(
                "inline payload exceeds limit: {} > {MAX_INLINE_PAYLOAD_BYTES}",
                self.inline_payload.len()
            )));
        }
        let expected_fds = self.expected_fd_count as usize;
        if expected_fds > MAX_HANDOVER_FDS {
            return Err(HandoverError::InvalidEnvelope(format!(
                "expected_fd_count exceeds limit: {expected_fds} > {MAX_HANDOVER_FDS}"
            )));
        }
        if actual_fd_count != expected_fds {
            return Err(HandoverError::InvalidEnvelope(format!(
                "FD batch count mismatch: envelope declares {expected_fds}, transport delivered {actual_fd_count}"
            )));
        }

        let mut used_fds = HashSet::with_capacity(expected_fds);
        let mut table_names = HashSet::with_capacity(self.tables.len());

        for t in &self.tables {
            if t.table_name.is_empty() || t.table_name.len() > MAX_LABEL_BYTES {
                return Err(HandoverError::InvalidEnvelope(
                    "table_name must be non-empty and within length limit".into(),
                ));
            }
            if !table_names.insert(t.table_name.as_str()) {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "duplicate table_name `{}` in handover envelope",
                    t.table_name
                )));
            }
            if (t.fd_index as usize) >= expected_fds {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "table `{}` fd_index {} out of bounds (expected_fd_count={expected_fds})",
                    t.table_name, t.fd_index
                )));
            }
            if !used_fds.insert(t.fd_index) {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "duplicate fd_index {} referenced by table `{}`",
                    t.fd_index, t.table_name
                )));
            }
        }

        for e in &self.extents {
            if e.label.len() > MAX_LABEL_BYTES {
                return Err(HandoverError::InvalidEnvelope(
                    "extent label exceeds length limit".into(),
                ));
            }
            if (e.fd_index as usize) >= expected_fds {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "extent `{}` fd_index {} out of bounds (expected_fd_count={expected_fds})",
                    e.label, e.fd_index
                )));
            }
            if !used_fds.insert(e.fd_index) {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "duplicate fd_index {} referenced by extent `{}`",
                    e.fd_index, e.label
                )));
            }
        }

        for ext in &self.external_fds {
            if ext.label.len() > MAX_LABEL_BYTES {
                return Err(HandoverError::InvalidEnvelope(
                    "external FD label exceeds length limit".into(),
                ));
            }
            if (ext.fd_index as usize) >= expected_fds {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "external FD `{}` fd_index {} out of bounds (expected_fd_count={expected_fds})",
                    ext.label, ext.fd_index
                )));
            }
            if !used_fds.insert(ext.fd_index) {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "duplicate fd_index {} referenced by external FD `{}`",
                    ext.fd_index, ext.label
                )));
            }
        }

        if used_fds.len() != expected_fds {
            return Err(HandoverError::InvalidEnvelope(format!(
                "unreferenced FDs in batch: {} descriptors cover {} FDs, but expected_fd_count is {expected_fds}",
                self.tables.len() + self.extents.len() + self.external_fds.len(),
                used_fds.len()
            )));
        }

        Ok(())
    }
}

/// Wire messages exchanged between Blue and Green over [`HandoverTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandoverMessage {
    /// Blue -> Green: transfer envelope (paired with `SCM_RIGHTS` FDs).
    Prepare { envelope: HandoverEnvelope },
    /// Green -> Blue: Green validated, upgraded tables, and staged state; waiting for `Commit`.
    Ready {
        handover_id: u64,
        placement_epoch: PlacementEpoch,
        green_build_id: u32,
    },
    /// Green -> Blue: Green rejected the handover before `Ready`; Blue should roll back.
    Reject { handover_id: u64, reason: String },
    /// Blue -> Green: THE SINGLE ATOMIC COMMIT POINT. Green resumes; Blue never thaws.
    Commit {
        handover_id: u64,
        placement_epoch: PlacementEpoch,
    },
    /// Green -> Blue: immediate commit-receipt confirmation sent after Green receives
    /// and validates `Commit` and strictly before Green resumes the guest.
    ///
    /// Prevents pre-commit orphan races on buffered transports (where `send(Commit)`
    /// could succeed into a socket/channel buffer after Green already crashed at
    /// `GreenAfterReadyBeforeCommit`): Blue transitions to `CommitSent` only after
    /// observing `CommitReceived`, while Green never resumes before sending it.
    CommitReceived { handover_id: u64 },
    /// Green -> Blue: best-effort acknowledgement after Green resumes the guest.
    CommitAck { handover_id: u64 },
    /// Blue -> Green: best-effort abort notice sent when Blue rolls back before `Commit`.
    Abort { handover_id: u64, reason: String },
}

const MSG_PREPARE: u8 = 1;
const MSG_READY: u8 = 2;
const MSG_REJECT: u8 = 3;
const MSG_COMMIT: u8 = 4;
const MSG_COMMIT_ACK: u8 = 5;
const MSG_ABORT: u8 = 6;
const MSG_COMMIT_RECEIVED: u8 = 7;

impl HandoverMessage {
    /// Encode this message into a framed binary payload starting with `"RVHO"` + version.
    pub fn encode(&self) -> Result<Vec<u8>, HandoverError> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&HANDOVER_MAGIC);
        out.extend_from_slice(&HANDOVER_PROTOCOL_VERSION.to_le_bytes());

        match self {
            Self::Prepare { envelope } => {
                out.push(MSG_PREPARE);
                encode_envelope(&mut out, envelope)?;
            }
            Self::Ready {
                handover_id,
                placement_epoch,
                green_build_id,
            } => {
                out.push(MSG_READY);
                out.extend_from_slice(&handover_id.to_le_bytes());
                out.extend_from_slice(&placement_epoch.0.to_le_bytes());
                out.extend_from_slice(&green_build_id.to_le_bytes());
            }
            Self::Reject {
                handover_id,
                reason,
            } => {
                out.push(MSG_REJECT);
                out.extend_from_slice(&handover_id.to_le_bytes());
                encode_str(&mut out, reason)?;
            }
            Self::Commit {
                handover_id,
                placement_epoch,
            } => {
                out.push(MSG_COMMIT);
                out.extend_from_slice(&handover_id.to_le_bytes());
                out.extend_from_slice(&placement_epoch.0.to_le_bytes());
            }
            Self::CommitReceived { handover_id } => {
                out.push(MSG_COMMIT_RECEIVED);
                out.extend_from_slice(&handover_id.to_le_bytes());
            }
            Self::CommitAck { handover_id } => {
                out.push(MSG_COMMIT_ACK);
                out.extend_from_slice(&handover_id.to_le_bytes());
            }
            Self::Abort {
                handover_id,
                reason,
            } => {
                out.push(MSG_ABORT);
                out.extend_from_slice(&handover_id.to_le_bytes());
                encode_str(&mut out, reason)?;
            }
        }

        if out.len() > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(HandoverError::Protocol(format!(
                "encoded handover message exceeds max size: {} > {MAX_HANDOVER_ENVELOPE_BYTES}",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Decode and strictly validate framing of a binary handover message.
    pub fn decode(bytes: &[u8]) -> Result<Self, HandoverError> {
        if bytes.len() > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(HandoverError::Protocol(format!(
                "handover frame exceeds max size: {} > {MAX_HANDOVER_ENVELOPE_BYTES}",
                bytes.len()
            )));
        }
        let mut cursor = bytes;
        let magic = take_fixed::<4>(&mut cursor, "magic")?;
        if magic != HANDOVER_MAGIC {
            return Err(HandoverError::Protocol(format!(
                "invalid handover magic: expected {:?}, got {:?}",
                HANDOVER_MAGIC, magic
            )));
        }
        let version = u16::from_le_bytes(take_fixed::<2>(&mut cursor, "version")?);
        if version != HANDOVER_PROTOCOL_VERSION {
            return Err(HandoverError::Protocol(format!(
                "unsupported handover protocol version {version} (expected {HANDOVER_PROTOCOL_VERSION})"
            )));
        }
        let tag = take_fixed::<1>(&mut cursor, "message kind")?[0];
        let msg = match tag {
            MSG_PREPARE => {
                let envelope = decode_envelope(&mut cursor)?;
                Self::Prepare { envelope }
            }
            MSG_READY => {
                let handover_id = u64::from_le_bytes(take_fixed::<8>(&mut cursor, "handover_id")?);
                let placement_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed::<8>(
                    &mut cursor,
                    "placement_epoch",
                )?));
                let green_build_id =
                    u32::from_le_bytes(take_fixed::<4>(&mut cursor, "green_build_id")?);
                Self::Ready {
                    handover_id,
                    placement_epoch,
                    green_build_id,
                }
            }
            MSG_REJECT => {
                let handover_id = u64::from_le_bytes(take_fixed::<8>(&mut cursor, "handover_id")?);
                let reason = decode_str(&mut cursor, "reject reason")?;
                Self::Reject {
                    handover_id,
                    reason,
                }
            }
            MSG_COMMIT => {
                let handover_id = u64::from_le_bytes(take_fixed::<8>(&mut cursor, "handover_id")?);
                let placement_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed::<8>(
                    &mut cursor,
                    "placement_epoch",
                )?));
                Self::Commit {
                    handover_id,
                    placement_epoch,
                }
            }
            MSG_COMMIT_RECEIVED => {
                let handover_id = u64::from_le_bytes(take_fixed::<8>(&mut cursor, "handover_id")?);
                Self::CommitReceived { handover_id }
            }
            MSG_COMMIT_ACK => {
                let handover_id = u64::from_le_bytes(take_fixed::<8>(&mut cursor, "handover_id")?);
                Self::CommitAck { handover_id }
            }
            MSG_ABORT => {
                let handover_id = u64::from_le_bytes(take_fixed::<8>(&mut cursor, "handover_id")?);
                let reason = decode_str(&mut cursor, "abort reason")?;
                Self::Abort {
                    handover_id,
                    reason,
                }
            }
            other => {
                return Err(HandoverError::Protocol(format!(
                    "unknown handover message tag {other}"
                )));
            }
        };

        if !cursor.is_empty() {
            return Err(HandoverError::Protocol(format!(
                "trailing {} bytes after handover message",
                cursor.len()
            )));
        }
        Ok(msg)
    }
}

fn encode_str(out: &mut Vec<u8>, s: &str) -> Result<(), HandoverError> {
    if s.len() > MAX_LABEL_BYTES {
        return Err(HandoverError::Protocol(format!(
            "string field too long: {} > {MAX_LABEL_BYTES}",
            s.len()
        )));
    }
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn decode_str(cursor: &mut &[u8], field: &str) -> Result<String, HandoverError> {
    let len = u32::from_le_bytes(take_fixed::<4>(cursor, field)?) as usize;
    if len > MAX_LABEL_BYTES {
        return Err(HandoverError::Protocol(format!(
            "{field} length {len} exceeds limit {MAX_LABEL_BYTES}"
        )));
    }
    let bytes = take_slice(cursor, len, field)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| HandoverError::Protocol(format!("{field} is not valid UTF-8")))
}

fn take_fixed<const N: usize>(cursor: &mut &[u8], field: &str) -> Result<[u8; N], HandoverError> {
    if cursor.len() < N {
        return Err(HandoverError::Protocol(format!(
            "truncated handover frame while reading {field} (need {N} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(N);
    *cursor = rest;
    let mut out = [0u8; N];
    out.copy_from_slice(head);
    Ok(out)
}

fn take_slice<'a>(
    cursor: &mut &'a [u8],
    len: usize,
    field: &str,
) -> Result<&'a [u8], HandoverError> {
    if cursor.len() < len {
        return Err(HandoverError::Protocol(format!(
            "truncated handover frame while reading {field} (need {len} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(head)
}

fn encode_envelope(out: &mut Vec<u8>, env: &HandoverEnvelope) -> Result<(), HandoverError> {
    if env.tables.len() > MAX_TABLE_DESCRIPTORS
        || env.extents.len() > MAX_EXTENT_DESCRIPTORS
        || env.external_fds.len() > MAX_EXTERNAL_FDS
        || env.inline_payload.len() > MAX_INLINE_PAYLOAD_BYTES
    {
        return Err(HandoverError::InvalidEnvelope(
            "envelope exceeds descriptor or inline payload bounds".into(),
        ));
    }
    let m = &env.metadata;
    out.extend_from_slice(&m.build_id.to_le_bytes());
    out.extend_from_slice(&m.min_compatible_build.to_le_bytes());
    out.extend_from_slice(&m.schema_epoch.to_le_bytes());
    out.extend_from_slice(&m.job_id.to_le_bytes());
    out.extend_from_slice(&m.placement_epoch.0.to_le_bytes());
    out.extend_from_slice(&m.handover_id.to_le_bytes());
    out.extend_from_slice(&env.expected_fd_count.to_le_bytes());

    match &env.manifest_id {
        None => out.push(0),
        Some(id) => {
            out.push(1);
            out.extend_from_slice(&id.to_bytes());
        }
    }

    out.extend_from_slice(&(env.tables.len() as u32).to_le_bytes());
    for t in &env.tables {
        encode_str(out, &t.table_name)?;
        out.extend_from_slice(&t.schema_epoch.to_le_bytes());
        out.extend_from_slice(&t.schema_digest.to_le_bytes());
        out.extend_from_slice(&t.byte_len.to_le_bytes());
        out.extend_from_slice(&t.fd_index.to_le_bytes());
    }

    out.extend_from_slice(&(env.extents.len() as u32).to_le_bytes());
    for e in &env.extents {
        out.extend_from_slice(&e.object_id.to_le_bytes());
        encode_str(out, &e.label)?;
        out.extend_from_slice(&e.byte_len.to_le_bytes());
        out.extend_from_slice(&e.fd_index.to_le_bytes());
        match &e.sha256 {
            None => out.push(0),
            Some(hash) => {
                out.push(1);
                out.extend_from_slice(hash);
            }
        }
    }

    out.extend_from_slice(&(env.external_fds.len() as u32).to_le_bytes());
    for ext in &env.external_fds {
        out.push(ext.kind as u8);
        out.extend_from_slice(&ext.logical_id.to_le_bytes());
        encode_str(out, &ext.label)?;
        out.extend_from_slice(&ext.fd_index.to_le_bytes());
    }

    out.extend_from_slice(&(env.inline_payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&env.inline_payload);
    Ok(())
}

fn decode_envelope(cursor: &mut &[u8]) -> Result<HandoverEnvelope, HandoverError> {
    let build_id = u32::from_le_bytes(take_fixed::<4>(cursor, "build_id")?);
    let min_compatible_build = u32::from_le_bytes(take_fixed::<4>(cursor, "min_compatible_build")?);
    let schema_epoch = u32::from_le_bytes(take_fixed::<4>(cursor, "schema_epoch")?);
    let job_id = JobId::from_le_bytes(take_fixed::<{ JobId::WIRE_LEN }>(cursor, "job_id")?);
    let placement_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed::<8>(
        cursor,
        "placement_epoch",
    )?));
    let handover_id = u64::from_le_bytes(take_fixed::<8>(cursor, "handover_id")?);
    let expected_fd_count = u32::from_le_bytes(take_fixed::<4>(cursor, "expected_fd_count")?);

    let has_manifest = take_fixed::<1>(cursor, "has_manifest")?[0];
    let manifest_id = match has_manifest {
        0 => None,
        1 => {
            let raw = take_fixed::<{ BlobId::WIRE_LEN }>(cursor, "manifest_id")?;
            Some(BlobId::from_bytes(raw))
        }
        other => {
            return Err(HandoverError::Protocol(format!(
                "invalid has_manifest flag {other}"
            )));
        }
    };

    let table_count = u32::from_le_bytes(take_fixed::<4>(cursor, "table_count")?) as usize;
    if table_count > MAX_TABLE_DESCRIPTORS {
        return Err(HandoverError::InvalidEnvelope(format!(
            "table_count {table_count} exceeds limit {MAX_TABLE_DESCRIPTORS}"
        )));
    }
    let mut tables = Vec::with_capacity(table_count);
    for _ in 0..table_count {
        let table_name = decode_str(cursor, "table_name")?;
        let t_epoch = u32::from_le_bytes(take_fixed::<4>(cursor, "table.schema_epoch")?);
        let schema_digest = u64::from_le_bytes(take_fixed::<8>(cursor, "table.schema_digest")?);
        let byte_len = u64::from_le_bytes(take_fixed::<8>(cursor, "table.byte_len")?);
        let fd_index = u32::from_le_bytes(take_fixed::<4>(cursor, "table.fd_index")?);
        tables.push(TableImageDescriptor {
            table_name,
            schema_epoch: t_epoch,
            schema_digest,
            byte_len,
            fd_index,
        });
    }

    let extent_count = u32::from_le_bytes(take_fixed::<4>(cursor, "extent_count")?) as usize;
    if extent_count > MAX_EXTENT_DESCRIPTORS {
        return Err(HandoverError::InvalidEnvelope(format!(
            "extent_count {extent_count} exceeds limit {MAX_EXTENT_DESCRIPTORS}"
        )));
    }
    let mut extents = Vec::with_capacity(extent_count);
    for _ in 0..extent_count {
        let object_id = u64::from_le_bytes(take_fixed::<8>(cursor, "extent.object_id")?);
        let label = decode_str(cursor, "extent.label")?;
        let byte_len = u64::from_le_bytes(take_fixed::<8>(cursor, "extent.byte_len")?);
        let fd_index = u32::from_le_bytes(take_fixed::<4>(cursor, "extent.fd_index")?);
        let has_hash = take_fixed::<1>(cursor, "extent.has_sha256")?[0];
        let sha256 = match has_hash {
            0 => None,
            1 => Some(take_fixed::<32>(cursor, "extent.sha256")?),
            other => {
                return Err(HandoverError::Protocol(format!(
                    "invalid extent has_sha256 flag {other}"
                )));
            }
        };
        extents.push(ExtentPayloadDescriptor {
            object_id,
            label,
            byte_len,
            fd_index,
            sha256,
        });
    }

    let ext_fd_count = u32::from_le_bytes(take_fixed::<4>(cursor, "external_fd_count")?) as usize;
    if ext_fd_count > MAX_EXTERNAL_FDS {
        return Err(HandoverError::InvalidEnvelope(format!(
            "external_fd_count {ext_fd_count} exceeds limit {MAX_EXTERNAL_FDS}"
        )));
    }
    let mut external_fds = Vec::with_capacity(ext_fd_count);
    for _ in 0..ext_fd_count {
        let kind = ExternalFdKind::from_u8(take_fixed::<1>(cursor, "external_fd.kind")?[0])?;
        let logical_id = u32::from_le_bytes(take_fixed::<4>(cursor, "external_fd.logical_id")?);
        let label = decode_str(cursor, "external_fd.label")?;
        let fd_index = u32::from_le_bytes(take_fixed::<4>(cursor, "external_fd.fd_index")?);
        external_fds.push(ExternalFdDescriptor {
            kind,
            logical_id,
            label,
            fd_index,
        });
    }

    let inline_len = u32::from_le_bytes(take_fixed::<4>(cursor, "inline_payload_len")?) as usize;
    if inline_len > MAX_INLINE_PAYLOAD_BYTES {
        return Err(HandoverError::InvalidEnvelope(format!(
            "inline_payload length {inline_len} exceeds limit {MAX_INLINE_PAYLOAD_BYTES}"
        )));
    }
    let inline_payload = take_slice(cursor, inline_len, "inline_payload")?.to_vec();

    Ok(HandoverEnvelope {
        metadata: HandoverMetadata {
            build_id,
            min_compatible_build,
            schema_epoch,
            job_id,
            placement_epoch,
            handover_id,
        },
        tables,
        extents,
        external_fds,
        manifest_id,
        inline_payload,
        expected_fd_count,
    })
}

/// Transport abstraction for exchanging framed handover messages and accompanying
/// file descriptors (or in-memory virtual FDs for deterministic testing).
///
/// `send_frame` borrows `&[Self::Fd]` so Blue retains ownership of its file
/// descriptors until `Commit` is sent, guaranteeing clean rollback on any
/// pre-commit failure.
pub trait HandoverTransport {
    /// File descriptor or backing buffer handle type transferred alongside frames.
    type Fd;

    /// Send one framed message payload along with an optional batch of FDs.
    fn send_frame(&mut self, payload: &[u8], fds: &[Self::Fd]) -> Result<(), HandoverError>;

    /// Receive one framed message payload along with any accompanying FDs.
    fn recv_frame(&mut self) -> Result<(Vec<u8>, Vec<Self::Fd>), HandoverError>;

    /// Send a typed [`HandoverMessage`] with accompanying FDs.
    fn send_message(
        &mut self,
        msg: &HandoverMessage,
        fds: &[Self::Fd],
    ) -> Result<(), HandoverError> {
        let encoded = msg.encode()?;
        self.send_frame(&encoded, fds)
    }

    /// Receive and decode a typed [`HandoverMessage`] with accompanying FDs.
    fn recv_message(&mut self) -> Result<(HandoverMessage, Vec<Self::Fd>), HandoverError> {
        let (bytes, fds) = self.recv_frame()?;
        let msg = HandoverMessage::decode(&bytes)?;
        Ok((msg, fds))
    }

    /// Close this transport endpoint so the peer promptly observes EOF while
    /// preserving any already-queued outbound frames.
    fn close(&mut self) {}
}

/// Virtual FD buffer used by [`InMemoryHandoverTransport`] for platform-independent
/// protocol, crash-injection, and schema-upgrade testing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InMemoryFd {
    pub bytes: Vec<u8>,
}

impl InMemoryFd {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}

/// Deterministic in-memory bidirectional [`HandoverTransport`] backed by `mpsc` channels.
pub struct InMemoryHandoverTransport {
    tx: Option<mpsc::Sender<(Vec<u8>, Vec<InMemoryFd>)>>,
    rx: Option<mpsc::Receiver<(Vec<u8>, Vec<InMemoryFd>)>>,
}

impl InMemoryHandoverTransport {
    /// Create a connected `(blue_end, green_end)` in-memory transport pair.
    pub fn pair() -> (Self, Self) {
        let (tx_a, rx_b) = mpsc::channel();
        let (tx_b, rx_a) = mpsc::channel();
        (
            Self {
                tx: Some(tx_a),
                rx: Some(rx_a),
            },
            Self {
                tx: Some(tx_b),
                rx: Some(rx_b),
            },
        )
    }
}

impl HandoverTransport for InMemoryHandoverTransport {
    type Fd = InMemoryFd;

    fn send_frame(&mut self, payload: &[u8], fds: &[Self::Fd]) -> Result<(), HandoverError> {
        if payload.len() > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(HandoverError::Protocol(format!(
                "frame exceeds max size: {} > {MAX_HANDOVER_ENVELOPE_BYTES}",
                payload.len()
            )));
        }
        if fds.len() > MAX_HANDOVER_FDS {
            return Err(HandoverError::Protocol(format!(
                "FD batch exceeds max size: {} > {MAX_HANDOVER_FDS}",
                fds.len()
            )));
        }
        let Some(tx) = self.tx.as_ref() else {
            return Err(HandoverError::Transport(
                "in-memory handover channel closed".into(),
            ));
        };
        tx.send((payload.to_vec(), fds.to_vec()))
            .map_err(|_| HandoverError::Transport("peer closed in-memory handover channel".into()))
    }

    fn recv_frame(&mut self) -> Result<(Vec<u8>, Vec<Self::Fd>), HandoverError> {
        let Some(rx) = self.rx.as_ref() else {
            return Err(HandoverError::Transport(
                "in-memory handover channel closed".into(),
            ));
        };
        rx.recv()
            .map_err(|_| HandoverError::Transport("peer closed in-memory handover channel".into()))
    }

    fn close(&mut self) {
        self.tx = None;
        self.rx = None;
    }
}

// ===========================================================================
// U2: Strict Single-Commit State Machine & PlacementEpochFence
// ===========================================================================

/// Explicit lifecycle phases of a blue-green handover.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum HandoverPhase {
    Idle,
    Preparing,
    Prepared,
    Transferring,
    AwaitingReady,
    Ready,
    /// Blue has sent `Commit`; Blue MUST NOT thaw or resume the guest even if `CommitAck` is lost.
    CommitSent,
    /// Ownership is committed to Green (Green has resumed, or Blue received `CommitAck`).
    Committed,
    /// Blue has cleanly exited / torn down without resuming the guest.
    BlueExited,
    /// Handover aborted strictly before `Commit`; Blue thawed/resumed the guest, Green never resumed.
    RolledBack,
}

/// Monotonic placement-epoch fence guarding the single-commit transition.
#[derive(Clone, Debug)]
pub struct PlacementEpochFence {
    min_placement_epoch: PlacementEpoch,
    active: bool,
}

impl PlacementEpochFence {
    /// Create an active fence requiring `placement_epoch >= min_placement_epoch`.
    pub fn new(min_placement_epoch: PlacementEpoch) -> Self {
        Self {
            min_placement_epoch,
            active: true,
        }
    }

    /// Revoke this lease fence (simulating lease loss before commit).
    pub fn revoke(&mut self) {
        self.active = false;
    }

    /// Return whether the lease fence is currently active.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Current minimum monotonic placement epoch.
    pub fn min_placement_epoch(&self) -> PlacementEpoch {
        self.min_placement_epoch
    }

    /// Verify that the fence is active and `epoch >= min_placement_epoch`.
    pub fn verify(&self, epoch: PlacementEpoch) -> Result<(), HandoverError> {
        if !self.active {
            return Err(HandoverError::PlacementEpochFenceRevoked);
        }
        if epoch < self.min_placement_epoch {
            return Err(HandoverError::StalePlacementEpoch {
                expected_min: self.min_placement_epoch,
                actual: epoch,
            });
        }
        Ok(())
    }

    /// Advance the monotonic epoch floor after a successful commit.
    pub fn advance(&mut self, committed_epoch: PlacementEpoch) -> Result<(), HandoverError> {
        self.verify(committed_epoch)?;
        self.min_placement_epoch = PlacementEpoch(committed_epoch.0.saturating_add(1));
        Ok(())
    }
}

/// Strict finite state machine enforcing the single-commit blue-green invariant.
#[derive(Clone, Debug)]
pub struct HandoverStateMachine {
    phase: HandoverPhase,
}

impl Default for HandoverStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoverStateMachine {
    /// Create a new state machine in [`HandoverPhase::Idle`].
    pub const fn new() -> Self {
        Self {
            phase: HandoverPhase::Idle,
        }
    }

    /// Return the current [`HandoverPhase`].
    pub const fn phase(&self) -> HandoverPhase {
        self.phase
    }

    /// Returns `true` iff Blue is still permitted to thaw/resume the guest.
    ///
    /// Strictly `false` once `CommitSent`, `Committed`, or `BlueExited` is reached.
    pub const fn can_blue_thaw(&self) -> bool {
        matches!(
            self.phase,
            HandoverPhase::Idle
                | HandoverPhase::Preparing
                | HandoverPhase::Prepared
                | HandoverPhase::Transferring
                | HandoverPhase::AwaitingReady
                | HandoverPhase::Ready
                | HandoverPhase::RolledBack
        )
    }

    /// Returns `true` iff Green is permitted to resume the guest.
    ///
    /// Strictly `true` ONLY in [`HandoverPhase::Committed`].
    pub const fn can_green_resume(&self) -> bool {
        matches!(self.phase, HandoverPhase::Committed)
    }

    /// Advance to `next`, rejecting any illegal phase transition.
    pub fn transition(&mut self, next: HandoverPhase) -> Result<(), HandoverError> {
        let legal = matches!(
            (self.phase, next),
            (HandoverPhase::Idle, HandoverPhase::Preparing)
                | (HandoverPhase::Idle, HandoverPhase::RolledBack)
                | (HandoverPhase::Preparing, HandoverPhase::Prepared)
                | (HandoverPhase::Preparing, HandoverPhase::RolledBack)
                | (HandoverPhase::Prepared, HandoverPhase::Transferring)
                | (HandoverPhase::Prepared, HandoverPhase::RolledBack)
                | (HandoverPhase::Transferring, HandoverPhase::AwaitingReady)
                | (HandoverPhase::Transferring, HandoverPhase::RolledBack)
                | (HandoverPhase::AwaitingReady, HandoverPhase::Ready)
                | (HandoverPhase::AwaitingReady, HandoverPhase::RolledBack)
                | (HandoverPhase::Ready, HandoverPhase::CommitSent)
                | (HandoverPhase::Ready, HandoverPhase::Committed)
                | (HandoverPhase::Ready, HandoverPhase::RolledBack)
                | (HandoverPhase::CommitSent, HandoverPhase::Committed)
                | (HandoverPhase::CommitSent, HandoverPhase::BlueExited)
                | (HandoverPhase::Committed, HandoverPhase::BlueExited)
        );
        if !legal {
            return Err(HandoverError::InvalidTransition {
                from: self.phase,
                to: next,
            });
        }
        self.phase = next;
        Ok(())
    }
}

// ===========================================================================
// U3: Crash Injection Hooks
// ===========================================================================

/// Every deterministic crash-injection boundary on Blue and Green.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum CrashPoint {
    BlueBeforePrepare,
    BlueAfterPrepareBeforeTransfer,
    BlueMidTransfer,
    BlueAfterTransferBeforeReady,
    BlueAfterReadyBeforeCommit,
    BlueAfterCommitBeforeExit,
    GreenBeforeReceive,
    GreenAfterReceiveBeforeUpgrade,
    GreenAfterUpgradeBeforeReady,
    GreenAfterReadyBeforeCommit,
    GreenAfterCommitBeforeAck,
}

impl CrashPoint {
    /// Complete list of all 11 crash points for exhaustive test iteration.
    pub const ALL: [Self; 11] = [
        Self::BlueBeforePrepare,
        Self::BlueAfterPrepareBeforeTransfer,
        Self::BlueMidTransfer,
        Self::BlueAfterTransferBeforeReady,
        Self::BlueAfterReadyBeforeCommit,
        Self::BlueAfterCommitBeforeExit,
        Self::GreenBeforeReceive,
        Self::GreenAfterReceiveBeforeUpgrade,
        Self::GreenAfterUpgradeBeforeReady,
        Self::GreenAfterReadyBeforeCommit,
        Self::GreenAfterCommitBeforeAck,
    ];

    /// Returns `true` if a crash at this point happens strictly AFTER Blue has
    /// sent `Commit` (so Green must own the guest and Blue must NOT thaw).
    pub const fn is_post_commit(self) -> bool {
        matches!(
            self,
            Self::BlueAfterCommitBeforeExit | Self::GreenAfterCommitBeforeAck
        )
    }
}

/// Thread-safe crash injector recording triggered points for verification.
#[derive(Clone, Debug, Default)]
pub struct CrashInjector {
    armed: Option<CrashPoint>,
    triggered: Arc<Mutex<Vec<CrashPoint>>>,
}

impl CrashInjector {
    /// No-op injector for normal production handovers.
    pub fn none() -> Self {
        Self::default()
    }

    /// Arm a deterministic crash at `point`.
    pub fn at(point: CrashPoint) -> Self {
        Self {
            armed: Some(point),
            triggered: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Check whether `point` is armed; if so, record it and return
    /// `Err(HandoverError::InjectedCrash(point))`.
    pub fn check(&self, point: CrashPoint) -> Result<(), HandoverError> {
        if self.armed == Some(point) {
            self.triggered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(point);
            return Err(HandoverError::InjectedCrash(point));
        }
        Ok(())
    }

    /// Return all crash points that fired during execution.
    pub fn triggered(&self) -> Vec<CrashPoint> {
        self.triggered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

// ===========================================================================
// U2 + U3: Blue and Green Protocol Drivers
// ===========================================================================

/// Outcome summary returned by [`run_blue_handover`].
#[derive(Debug)]
pub struct BlueHandoverOutcome {
    /// Terminal state machine phase on Blue.
    pub final_phase: HandoverPhase,
    /// `true` iff Blue still owns the running guest (either aborted before STW
    /// or rolled back and thawed). Strictly `false` once `Commit` is sent!
    pub guest_owned_by_blue: bool,
    /// `true` iff Blue sent the atomic `Commit` message.
    pub commit_sent: bool,
    /// `true` iff Blue received `CommitAck` from Green.
    pub ack_received: bool,
    /// `true` iff Blue called `thaw_on_rollback` after stopping the guest.
    pub rolled_back: bool,
    /// `true` iff Blue called `exit_after_commit` to tear down without thawing.
    pub exited_without_thaw: bool,
    /// Underlying error if handover did not complete cleanly.
    pub error: Option<HandoverError>,
}

/// Outcome summary returned by [`run_green_handover`].
#[derive(Debug)]
pub struct GreenHandoverOutcome {
    /// Terminal state machine phase on Green.
    pub final_phase: HandoverPhase,
    /// `true` iff Green owns the running guest (`resumed == true`).
    pub guest_owned_by_green: bool,
    /// `true` iff Green resumed the guest upon receiving `Commit`.
    pub resumed: bool,
    /// `true` iff Green sent `CommitAck` back to Blue.
    pub ack_sent: bool,
    /// `true` iff Green sent `Reject` before `Ready`.
    pub rejected: bool,
    /// Underlying error if handover did not complete cleanly.
    pub error: Option<HandoverError>,
}

/// Callbacks supplied by Blue to [`run_blue_handover`].
pub trait BlueHandoverCallbacks<Fd> {
    /// Freeze the guest (STW) and build the handover envelope + FD batch.
    fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<Fd>), HandoverError>;

    /// Thaw and resume the guest on Blue after a pre-commit failure or rejection.
    /// NEVER called once `Commit` has been sent.
    fn thaw_on_rollback(&mut self);

    /// Tear down Blue without thawing or resuming the guest after `Commit` is sent.
    fn exit_after_commit(&mut self);
}

/// Callbacks supplied by Green to [`run_green_handover`].
pub trait GreenHandoverCallbacks<Fd> {
    /// Load, verify, and schema-upgrade all transferred tables/extents/FDs into
    /// staged Green state (without resuming the guest yet!).
    fn load_and_upgrade(
        &mut self,
        envelope: &HandoverEnvelope,
        fds: Vec<Fd>,
    ) -> Result<(), HandoverError>;

    /// Resume the staged guest on Green. Called ONLY after receiving `Commit`.
    fn resume_guest(&mut self) -> Result<(), HandoverError>;

    /// Discard any staged state if handover aborts before `Commit`.
    fn abort_staged(&mut self);
}

/// Execute the Blue side of the single-commit blue-green handover protocol.
pub fn run_blue_handover<T: HandoverTransport>(
    transport: &mut T,
    lease_fence: &mut PlacementEpochFence,
    injector: &CrashInjector,
    callbacks: &mut dyn BlueHandoverCallbacks<T::Fd>,
) -> BlueHandoverOutcome {
    let mut sm = HandoverStateMachine::new();

    // 1. Pre-prepare crash point (guest has not even been stopped yet).
    if let Err(err) = injector.check(CrashPoint::BlueBeforePrepare) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        return BlueHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_blue: true,
            commit_sent: false,
            ack_received: false,
            rolled_back: false,
            exited_without_thaw: false,
            error: Some(err),
        };
    }

    // 2. Preparing -> Prepared (guest is now frozen / STW).
    if let Err(err) = sm.transition(HandoverPhase::Preparing) {
        transport.close();
        return BlueHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_blue: true,
            commit_sent: false,
            ack_received: false,
            rolled_back: false,
            exited_without_thaw: false,
            error: Some(err),
        };
    }

    let (envelope, fds) = match callbacks.prepare() {
        Ok(pair) => pair,
        Err(err) => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.thaw_on_rollback();
            return BlueHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_blue: true,
                commit_sent: false,
                ack_received: false,
                rolled_back: true,
                exited_without_thaw: false,
                error: Some(err),
            };
        }
    };

    let rollback = |sm: &mut HandoverStateMachine,
                    callbacks: &mut dyn BlueHandoverCallbacks<T::Fd>,
                    transport: &mut T,
                    handover_id: u64,
                    send_abort: bool,
                    err: HandoverError|
     -> BlueHandoverOutcome {
        debug_assert!(
            sm.can_blue_thaw(),
            "BUG: attempted Blue rollback after Commit!"
        );
        if send_abort {
            let _ = transport.send_message(
                &HandoverMessage::Abort {
                    handover_id,
                    reason: err.to_string(),
                },
                &[],
            );
        }
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.thaw_on_rollback();
        BlueHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_blue: true,
            commit_sent: false,
            ack_received: false,
            rolled_back: true,
            exited_without_thaw: false,
            error: Some(err),
        }
    };

    let handover_id = envelope.metadata.handover_id;
    let placement_epoch = envelope.metadata.placement_epoch;

    if let Err(err) = envelope.validate(fds.len()) {
        return rollback(&mut sm, callbacks, transport, handover_id, false, err);
    }
    if let Err(err) = lease_fence.verify(placement_epoch) {
        return rollback(&mut sm, callbacks, transport, handover_id, false, err);
    }
    if let Err(err) = sm.transition(HandoverPhase::Prepared) {
        return rollback(&mut sm, callbacks, transport, handover_id, false, err);
    }

    // 3. AfterPrepareBeforeTransfer crash point.
    if let Err(err) = injector.check(CrashPoint::BlueAfterPrepareBeforeTransfer) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }

    // 4. Transferring -> AwaitingReady.
    if let Err(err) = sm.transition(HandoverPhase::Transferring) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }
    if let Err(err) = injector.check(CrashPoint::BlueMidTransfer) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }

    let prepare_msg = HandoverMessage::Prepare { envelope };
    if let Err(err) = transport.send_message(&prepare_msg, &fds) {
        return rollback(&mut sm, callbacks, transport, handover_id, false, err);
    }

    if let Err(err) = sm.transition(HandoverPhase::AwaitingReady) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }
    if let Err(err) = injector.check(CrashPoint::BlueAfterTransferBeforeReady) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }

    // 5. Wait for Green's `Ready` (or `Reject`).
    let (reply, _reply_fds) = match transport.recv_message() {
        Ok(msg) => msg,
        Err(err) => {
            return rollback(&mut sm, callbacks, transport, handover_id, false, err);
        }
    };

    match reply {
        HandoverMessage::Ready {
            handover_id: rx_id,
            placement_epoch: rx_epoch,
            green_build_id: _,
        } => {
            if rx_id != handover_id {
                return rollback(
                    &mut sm,
                    callbacks,
                    transport,
                    handover_id,
                    true,
                    HandoverError::HandoverIdMismatch {
                        expected: handover_id,
                        actual: rx_id,
                    },
                );
            }
            if rx_epoch != placement_epoch {
                return rollback(
                    &mut sm,
                    callbacks,
                    transport,
                    handover_id,
                    true,
                    HandoverError::StalePlacementEpoch {
                        expected_min: placement_epoch,
                        actual: rx_epoch,
                    },
                );
            }
        }
        HandoverMessage::Reject {
            handover_id: _,
            reason,
        } => {
            return rollback(
                &mut sm,
                callbacks,
                transport,
                handover_id,
                false,
                HandoverError::RejectedByPeer(reason),
            );
        }
        other => {
            return rollback(
                &mut sm,
                callbacks,
                transport,
                handover_id,
                true,
                HandoverError::Protocol(format!("expected Ready or Reject, got {other:?}")),
            );
        }
    }

    if let Err(err) = sm.transition(HandoverPhase::Ready) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }

    // 6. Final pre-commit checks: crash point + monotonic PlacementEpochFence re-verification.
    if let Err(err) = injector.check(CrashPoint::BlueAfterReadyBeforeCommit) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }
    if let Err(err) = lease_fence.verify(placement_epoch) {
        return rollback(&mut sm, callbacks, transport, handover_id, true, err);
    }

    // 7. THE SINGLE ATOMIC COMMIT POINT: send `Commit` to Green and wait for
    //    Green's `CommitReceived` confirmation before entering `CommitSent`.
    //
    //    Buffered transports (`InMemoryHandoverTransport` mpsc channels and Unix
    //    `SOCK_STREAM` kernel buffers) can accept `send_message(&Commit)` even if
    //    Green crashed immediately after `Ready` (`GreenAfterReadyBeforeCommit`)
    //    and never read `Commit`. Green sends `CommitReceived` only after reading
    //    and validating `Commit` and strictly before calling `resume_guest()`.
    //    Therefore:
    //    - EOF / Reject / mismatch before `CommitReceived` guarantees Green never
    //      resumed, so Blue can safely roll back and thaw (zero orphan).
    //    - Observing `CommitReceived` guarantees Green committed to resuming, so
    //      Blue transitions to `CommitSent` and MUST NEVER thaw (even if
    //      `CommitAck` is later lost at `GreenAfterCommitBeforeAck`).
    let commit_msg = HandoverMessage::Commit {
        handover_id,
        placement_epoch,
    };
    if let Err(err) = transport.send_message(&commit_msg, &[]) {
        // Send failed before hitting the wire -> Green never received Commit -> safe to roll back.
        return rollback(&mut sm, callbacks, transport, handover_id, false, err);
    }

    match transport.recv_message() {
        Ok((HandoverMessage::CommitReceived { handover_id: rx_id }, _)) if rx_id == handover_id => {
        }
        Ok((HandoverMessage::CommitReceived { handover_id: rx_id }, _)) => {
            return rollback(
                &mut sm,
                callbacks,
                transport,
                handover_id,
                false,
                HandoverError::HandoverIdMismatch {
                    expected: handover_id,
                    actual: rx_id,
                },
            );
        }
        Ok((HandoverMessage::Reject { reason, .. }, _)) => {
            return rollback(
                &mut sm,
                callbacks,
                transport,
                handover_id,
                false,
                HandoverError::RejectedByPeer(reason),
            );
        }
        Ok((other, _)) => {
            return rollback(
                &mut sm,
                callbacks,
                transport,
                handover_id,
                false,
                HandoverError::Protocol(format!(
                    "expected CommitReceived after Commit, got {other:?}"
                )),
            );
        }
        Err(err) => {
            // Peer closed before sending `CommitReceived` -> Green never resumed -> safe to roll back.
            return rollback(&mut sm, callbacks, transport, handover_id, false, err);
        }
    }

    // Commit has been received by Green! From this instant onward, Blue MUST NOT thaw or resume.
    let _ = sm.transition(HandoverPhase::CommitSent);
    let _ = lease_fence.advance(placement_epoch);

    if let Err(err) = injector.check(CrashPoint::BlueAfterCommitBeforeExit) {
        // Even on a post-commit crash, Blue MUST tear down without thawing!
        transport.close();
        callbacks.exit_after_commit();
        let _ = sm.transition(HandoverPhase::BlueExited);
        return BlueHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_blue: false,
            commit_sent: true,
            ack_received: false,
            rolled_back: false,
            exited_without_thaw: true,
            error: Some(err),
        };
    }

    // 8. Best-effort wait for `CommitAck`. Loss of `CommitAck` MUST NOT cause Blue to thaw.
    let (ack_received, ack_err) = match transport.recv_message() {
        Ok((HandoverMessage::CommitAck { handover_id: rx_id }, _)) if rx_id == handover_id => {
            let _ = sm.transition(HandoverPhase::Committed);
            (true, None)
        }
        Ok((HandoverMessage::CommitAck { handover_id: rx_id }, _)) => (
            false,
            Some(HandoverError::HandoverIdMismatch {
                expected: handover_id,
                actual: rx_id,
            }),
        ),
        Ok((other, _)) => (
            false,
            Some(HandoverError::Protocol(format!(
                "expected CommitAck after Commit, got {other:?}"
            ))),
        ),
        Err(err) => (false, Some(err)),
    };

    callbacks.exit_after_commit();
    let _ = sm.transition(HandoverPhase::BlueExited);

    BlueHandoverOutcome {
        final_phase: sm.phase(),
        guest_owned_by_blue: false,
        commit_sent: true,
        ack_received,
        rolled_back: false,
        exited_without_thaw: true,
        error: ack_err,
    }
}

/// Execute the Green side of the single-commit blue-green handover protocol.
pub fn run_green_handover<T: HandoverTransport>(
    transport: &mut T,
    green_build_id: u32,
    lease_fence: &mut PlacementEpochFence,
    injector: &CrashInjector,
    callbacks: &mut dyn GreenHandoverCallbacks<T::Fd>,
) -> GreenHandoverOutcome {
    let mut sm = HandoverStateMachine::new();

    if let Err(err) = injector.check(CrashPoint::GreenBeforeReceive) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    let _ = sm.transition(HandoverPhase::Preparing);

    // 1. Receive `Prepare` + accompanying FDs.
    let (msg, fds) = match transport.recv_message() {
        Ok(pair) => pair,
        Err(err) => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.abort_staged();
            return GreenHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_green: false,
                resumed: false,
                ack_sent: false,
                rejected: false,
                error: Some(err),
            };
        }
    };

    let envelope = match msg {
        HandoverMessage::Prepare { envelope } => envelope,
        HandoverMessage::Abort { reason, .. } => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.abort_staged();
            return GreenHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_green: false,
                resumed: false,
                ack_sent: false,
                rejected: false,
                error: Some(HandoverError::AbortedByPeer(reason)),
            };
        }
        other => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.abort_staged();
            return GreenHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_green: false,
                resumed: false,
                ack_sent: false,
                rejected: false,
                error: Some(HandoverError::Protocol(format!(
                    "expected Prepare, got {other:?}"
                ))),
            };
        }
    };

    let handover_id = envelope.metadata.handover_id;
    let placement_epoch = envelope.metadata.placement_epoch;

    let reject = |sm: &mut HandoverStateMachine,
                  callbacks: &mut dyn GreenHandoverCallbacks<T::Fd>,
                  transport: &mut T,
                  err: HandoverError|
     -> GreenHandoverOutcome {
        let _ = transport.send_message(
            &HandoverMessage::Reject {
                handover_id,
                reason: err.to_string(),
            },
            &[],
        );
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: true,
            error: Some(err),
        }
    };

    // 2. Validate envelope, FD count, build compatibility, and PlacementEpochFence.
    if let Err(err) = envelope.validate(fds.len()) {
        return reject(&mut sm, callbacks, transport, err);
    }
    if let Err(SnapshotError::IncompatibleBuild { required, current }) =
        SchemaRegistry::check_build_compat(envelope.metadata.min_compatible_build, green_build_id)
    {
        return reject(
            &mut sm,
            callbacks,
            transport,
            HandoverError::IncompatibleBuild { required, current },
        );
    }
    if let Err(err) = lease_fence.verify(placement_epoch) {
        return reject(&mut sm, callbacks, transport, err);
    }

    if let Err(err) = injector.check(CrashPoint::GreenAfterReceiveBeforeUpgrade) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    // 3. Load and schema-upgrade tables + stage state (guest NOT resumed yet).
    if let Err(err) = callbacks.load_and_upgrade(&envelope, fds) {
        return reject(&mut sm, callbacks, transport, err);
    }

    let _ = sm.transition(HandoverPhase::Prepared);
    let _ = sm.transition(HandoverPhase::Transferring);
    let _ = sm.transition(HandoverPhase::AwaitingReady);

    if let Err(err) = injector.check(CrashPoint::GreenAfterUpgradeBeforeReady) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    // 4. Send `Ready` to Blue and wait for `Commit`.
    let ready_msg = HandoverMessage::Ready {
        handover_id,
        placement_epoch,
        green_build_id,
    };
    if let Err(err) = transport.send_message(&ready_msg, &[]) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }
    let _ = sm.transition(HandoverPhase::Ready);

    if let Err(err) = injector.check(CrashPoint::GreenAfterReadyBeforeCommit) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    // 5. Wait for `Commit` (or `Abort` / EOF). Green NEVER resumes without `Commit`!
    let (decision, _) = match transport.recv_message() {
        Ok(pair) => pair,
        Err(err) => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.abort_staged();
            return GreenHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_green: false,
                resumed: false,
                ack_sent: false,
                rejected: false,
                error: Some(err),
            };
        }
    };

    match decision {
        HandoverMessage::Commit {
            handover_id: rx_id,
            placement_epoch: rx_epoch,
        } => {
            if rx_id != handover_id {
                transport.close();
                let _ = sm.transition(HandoverPhase::RolledBack);
                callbacks.abort_staged();
                return GreenHandoverOutcome {
                    final_phase: sm.phase(),
                    guest_owned_by_green: false,
                    resumed: false,
                    ack_sent: false,
                    rejected: false,
                    error: Some(HandoverError::HandoverIdMismatch {
                        expected: handover_id,
                        actual: rx_id,
                    }),
                };
            }
            if rx_epoch != placement_epoch {
                transport.close();
                let _ = sm.transition(HandoverPhase::RolledBack);
                callbacks.abort_staged();
                return GreenHandoverOutcome {
                    final_phase: sm.phase(),
                    guest_owned_by_green: false,
                    resumed: false,
                    ack_sent: false,
                    rejected: false,
                    error: Some(HandoverError::StalePlacementEpoch {
                        expected_min: placement_epoch,
                        actual: rx_epoch,
                    }),
                };
            }
            if let Err(err) = lease_fence.verify(rx_epoch) {
                transport.close();
                let _ = sm.transition(HandoverPhase::RolledBack);
                callbacks.abort_staged();
                return GreenHandoverOutcome {
                    final_phase: sm.phase(),
                    guest_owned_by_green: false,
                    resumed: false,
                    ack_sent: false,
                    rejected: false,
                    error: Some(err),
                };
            }
        }
        HandoverMessage::Abort { reason, .. } => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.abort_staged();
            return GreenHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_green: false,
                resumed: false,
                ack_sent: false,
                rejected: false,
                error: Some(HandoverError::AbortedByPeer(reason)),
            };
        }
        other => {
            transport.close();
            let _ = sm.transition(HandoverPhase::RolledBack);
            callbacks.abort_staged();
            return GreenHandoverOutcome {
                final_phase: sm.phase(),
                guest_owned_by_green: false,
                resumed: false,
                ack_sent: false,
                rejected: false,
                error: Some(HandoverError::Protocol(format!(
                    "expected Commit or Abort, got {other:?}"
                ))),
            };
        }
    }

    // 6. Commit received and validated! Send `CommitReceived` strictly BEFORE
    //    advancing the fence or resuming the guest. If `CommitReceived` fails to
    //    send, Blue will not observe `CommitReceived` and will roll back/thaw, so
    //    Green MUST abort without resuming to prevent split-brain.
    if let Err(err) = transport.send_message(&HandoverMessage::CommitReceived { handover_id }, &[])
    {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    if let Err(err) = lease_fence.advance(placement_epoch) {
        transport.close();
        let _ = sm.transition(HandoverPhase::RolledBack);
        callbacks.abort_staged();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    let _ = sm.transition(HandoverPhase::Committed);
    debug_assert!(sm.can_green_resume());

    if let Err(err) = callbacks.resume_guest() {
        transport.close();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: false,
            resumed: false,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    // 7. Post-commit crash point before sending `CommitAck`. Guest IS running on Green!
    if let Err(err) = injector.check(CrashPoint::GreenAfterCommitBeforeAck) {
        transport.close();
        return GreenHandoverOutcome {
            final_phase: sm.phase(),
            guest_owned_by_green: true,
            resumed: true,
            ack_sent: false,
            rejected: false,
            error: Some(err),
        };
    }

    // 8. Best-effort `CommitAck`.
    let ack_sent = transport
        .send_message(&HandoverMessage::CommitAck { handover_id }, &[])
        .is_ok();

    GreenHandoverOutcome {
        final_phase: sm.phase(),
        guest_owned_by_green: true,
        resumed: true,
        ack_sent,
        rejected: false,
        error: None,
    }
}

// ===========================================================================
// U4: Multi-Version Table Schema-Upgrade Loader for Handover
// ===========================================================================

/// Per-table result reported by [`load_handover_tables`].
#[derive(Clone, Debug)]
pub struct LoadedHandoverTable {
    pub table_name: String,
    pub from_epoch: u32,
    pub to_epoch: u32,
    pub upgraded: bool,
    pub info: TableSnapshotInfo,
}

/// Validate and load all transferred table images from `envelope.tables` into
/// Green's `targets`, verifying byte lengths, schema epochs, and deterministic
/// [`table_schema_digest`]s, and applying single- or multi-hop upgrades via
/// [`SchemaRegistry`].
///
/// `read_fd_bytes` maps a descriptor's `fd_index` to its raw persisted table
/// image bytes (e.g. from an [`InMemoryFd`] or a Linux `memfd` / anonymous file).
pub fn load_handover_tables<F>(
    envelope: &HandoverEnvelope,
    schema_registry: &SchemaRegistry,
    targets: &mut [&mut dyn SnapshotTableTarget],
    mut read_fd_bytes: F,
) -> Result<Vec<LoadedHandoverTable>, HandoverError>
where
    F: FnMut(u32) -> Result<Vec<u8>, HandoverError>,
{
    let mut target_map: HashMap<String, usize> = HashMap::with_capacity(targets.len());
    for (idx, tgt) in targets.iter().enumerate() {
        target_map.insert(tgt.table_name().to_owned(), idx);
    }

    let mut loaded = Vec::with_capacity(envelope.tables.len());

    for desc in &envelope.tables {
        let Some(&target_idx) = target_map.get(&desc.table_name) else {
            return Err(HandoverError::Snapshot(SnapshotError::TableNotFound(
                desc.table_name.clone(),
            )));
        };

        let raw_bytes = read_fd_bytes(desc.fd_index)?;
        if raw_bytes.len() as u64 != desc.byte_len {
            return Err(HandoverError::PayloadLengthMismatch {
                label: desc.table_name.clone(),
                expected: desc.byte_len,
                actual: raw_bytes.len(),
            });
        }

        // Inspect persisted table snapshot header and verify both schema_epoch and digest!
        let inspected = inspect_snapshot(&raw_bytes).map_err(SnapshotError::from)?;
        if inspected.schema.schema_version != desc.schema_epoch {
            return Err(HandoverError::SchemaEpochMismatch {
                table_name: desc.table_name.clone(),
                expected: desc.schema_epoch,
                actual: inspected.schema.schema_version,
            });
        }
        let actual_digest = table_schema_digest(&inspected.schema);
        if actual_digest != desc.schema_digest {
            return Err(HandoverError::SchemaDigestMismatch {
                table_name: desc.table_name.clone(),
                expected: desc.schema_digest,
                actual: actual_digest,
            });
        }

        let target = &mut targets[target_idx];
        let target_schema = target.target_schema();
        let from_epoch = desc.schema_epoch;
        let to_epoch = target_schema.schema_version;

        // Explicitly reject schema downgrades (v3 -> v1).
        if from_epoch > to_epoch {
            return Err(HandoverError::Snapshot(
                SnapshotError::SchemaUpgradeMissing {
                    table_name: desc.table_name.clone(),
                    from_epoch,
                    to_epoch,
                },
            ));
        }

        let upgrade = schema_registry.resolve_upgrade(&desc.table_name, from_epoch, to_epoch)?;
        let upgraded = upgrade.is_some();
        let upgrade_ref: Option<&dyn TableSchemaUpgrade> =
            upgrade.as_deref().map(|u| u as &dyn TableSchemaUpgrade);
        let info = target
            .restore_from_images(&raw_bytes, &[], upgrade_ref)
            .map_err(SnapshotError::from)?;

        loaded.push(LoadedHandoverTable {
            table_name: desc.table_name.clone(),
            from_epoch,
            to_epoch,
            upgraded,
            info,
        });
    }

    Ok(loaded)
}
