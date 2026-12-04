use std::sync::{Arc, Mutex, mpsc};

use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};

use super::{
    MAX_MIGRATION_FRAME_BYTES, MAX_MIGRATION_MANIFEST_BYTES, MAX_REASON_BYTES,
    MIGRATION_WIRE_MAGIC, MIGRATION_WIRE_VERSION, MigrationError, MigrationLeaseFence,
    TransientMigrationManifest,
};
use crate::cpu_compat::GuestCpuFeatures;

/// Wire messages exchanged between [`SourceMigrationDriver`] and [`TargetMigrationDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MigrationMessage {
    /// Source -> Target: declare migration intent, epoch transition, and CPU fingerprint.
    PrepareIntent {
        move_id: u64,
        job_id: JobId,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        cpu_fingerprint: GuestCpuFeatures,
    },
    /// Target -> Source: intent validated (epoch + CPU compatible); ready for freeze.
    PrepareAck {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Source -> Target: guest frozen (STW); transfer transient peer-range manifest + fence.
    FreezeAndManifest {
        transient_manifest: TransientMigrationManifest,
        lease_fence: MigrationLeaseFence,
    },
    /// Target -> Source: manifest staged and verified; waiting for atomic `Commit`.
    TargetReady {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Source -> Target: THE SINGLE ATOMIC COMMIT POINT.
    Commit {
        move_id: u64,
        to_epoch: PlacementEpoch,
        lease_fence: MigrationLeaseFence,
    },
    /// Target -> Source: immediate commit-receipt confirmation sent strictly BEFORE
    /// Target resumes the sandbox (eliminates buffered-transport orphan races).
    CommitReceived {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Target -> Source: best-effort completion acknowledgement sent AFTER Target resumes.
    CommitAck {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Either side -> Peer: explicit abort before commit.
    Abort { move_id: u64, reason: String },
}

const MMSG_PREPARE_INTENT: u8 = 1;
const MMSG_PREPARE_ACK: u8 = 2;
const MMSG_FREEZE_AND_MANIFEST: u8 = 3;
const MMSG_TARGET_READY: u8 = 4;
const MMSG_COMMIT: u8 = 5;
const MMSG_COMMIT_RECEIVED: u8 = 6;
const MMSG_COMMIT_ACK: u8 = 7;
const MMSG_ABORT: u8 = 8;

impl MigrationMessage {
    /// Encode this message into a versioned `RVMW` binary frame.
    pub fn encode(&self) -> Result<Vec<u8>, MigrationError> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&MIGRATION_WIRE_MAGIC);
        out.extend_from_slice(&MIGRATION_WIRE_VERSION.to_le_bytes());

        match self {
            Self::PrepareIntent {
                move_id,
                job_id,
                from_epoch,
                to_epoch,
                cpu_fingerprint,
            } => {
                out.push(MMSG_PREPARE_INTENT);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&from_epoch.0.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
                let cpu_bytes = cpu_fingerprint.encode_bytes();
                let cpu_len = u32::try_from(cpu_bytes.len()).map_err(|_| {
                    MigrationError::Protocol("cpu_fingerprint length exceeds u32::MAX".into())
                })?;
                out.extend_from_slice(&cpu_len.to_le_bytes());
                out.extend_from_slice(&cpu_bytes);
            }
            Self::PrepareAck { move_id, to_epoch } => {
                out.push(MMSG_PREPARE_ACK);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::FreezeAndManifest {
                transient_manifest,
                lease_fence,
            } => {
                out.push(MMSG_FREEZE_AND_MANIFEST);
                let manifest_bytes = transient_manifest.encode()?;
                let m_len = u32::try_from(manifest_bytes.len()).map_err(|_| {
                    MigrationError::Protocol("manifest length exceeds u32::MAX".into())
                })?;
                out.extend_from_slice(&m_len.to_le_bytes());
                out.extend_from_slice(&manifest_bytes);
                encode_lease_fence(&mut out, lease_fence);
            }
            Self::TargetReady { move_id, to_epoch } => {
                out.push(MMSG_TARGET_READY);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::Commit {
                move_id,
                to_epoch,
                lease_fence,
            } => {
                out.push(MMSG_COMMIT);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
                encode_lease_fence(&mut out, lease_fence);
            }
            Self::CommitReceived { move_id, to_epoch } => {
                out.push(MMSG_COMMIT_RECEIVED);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::CommitAck { move_id, to_epoch } => {
                out.push(MMSG_COMMIT_ACK);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::Abort { move_id, reason } => {
                out.push(MMSG_ABORT);
                out.extend_from_slice(&move_id.to_le_bytes());
                if reason.len() > MAX_REASON_BYTES {
                    return Err(MigrationError::Protocol(format!(
                        "abort reason exceeds max length: {} > {MAX_REASON_BYTES}",
                        reason.len()
                    )));
                }
                let r_len = u32::try_from(reason.len()).map_err(|_| {
                    MigrationError::Protocol("abort reason length exceeds u32::MAX".into())
                })?;
                out.extend_from_slice(&r_len.to_le_bytes());
                out.extend_from_slice(reason.as_bytes());
            }
        }

        if out.len() > MAX_MIGRATION_FRAME_BYTES {
            return Err(MigrationError::Protocol(format!(
                "encoded migration message exceeds max size: {} > {MAX_MIGRATION_FRAME_BYTES}",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Decode and strictly validate a versioned `RVMW` binary frame.
    pub fn decode(bytes: &[u8]) -> Result<Self, MigrationError> {
        if bytes.len() > MAX_MIGRATION_FRAME_BYTES {
            return Err(MigrationError::Protocol(format!(
                "migration frame exceeds max size: {} > {MAX_MIGRATION_FRAME_BYTES}",
                bytes.len()
            )));
        }
        let mut cursor = bytes;
        let magic = take_fixed_wire::<4>(&mut cursor, "magic")?;
        if magic != MIGRATION_WIRE_MAGIC {
            return Err(MigrationError::Protocol(format!(
                "invalid migration wire magic: expected {:?}, got {:?}",
                MIGRATION_WIRE_MAGIC, magic
            )));
        }
        let version = u16::from_le_bytes(take_fixed_wire::<2>(&mut cursor, "version")?);
        if version != MIGRATION_WIRE_VERSION {
            return Err(MigrationError::Protocol(format!(
                "unsupported migration wire version {version} (expected {MIGRATION_WIRE_VERSION})"
            )));
        }
        let tag = take_fixed_wire::<1>(&mut cursor, "message tag")?[0];
        let msg = match tag {
            MMSG_PREPARE_INTENT => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let job_id = JobId::from_le_bytes(take_fixed_wire::<{ JobId::WIRE_LEN }>(
                    &mut cursor,
                    "job_id",
                )?);
                let from_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "from_epoch",
                )?));
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                let cpu_len =
                    u32::from_le_bytes(take_fixed_wire::<4>(&mut cursor, "cpu_len")?) as usize;
                if cpu_len > 256 {
                    return Err(MigrationError::Protocol(format!(
                        "cpu_fingerprint length {cpu_len} exceeds limit 256"
                    )));
                }
                let cpu_slice = take_slice_wire(&mut cursor, cpu_len, "cpu_fingerprint")?;
                let cpu_fingerprint = GuestCpuFeatures::decode_bytes(cpu_slice)?;
                Self::PrepareIntent {
                    move_id,
                    job_id,
                    from_epoch,
                    to_epoch,
                    cpu_fingerprint,
                }
            }
            MMSG_PREPARE_ACK => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::PrepareAck { move_id, to_epoch }
            }
            MMSG_FREEZE_AND_MANIFEST => {
                let m_len =
                    u32::from_le_bytes(take_fixed_wire::<4>(&mut cursor, "manifest_len")?) as usize;
                if m_len > MAX_MIGRATION_MANIFEST_BYTES {
                    return Err(MigrationError::Protocol(format!(
                        "manifest length {m_len} exceeds limit {MAX_MIGRATION_MANIFEST_BYTES}"
                    )));
                }
                let m_slice = take_slice_wire(&mut cursor, m_len, "transient_manifest")?;
                let transient_manifest = TransientMigrationManifest::decode(m_slice)?;
                let lease_fence = decode_lease_fence(&mut cursor)?;
                Self::FreezeAndManifest {
                    transient_manifest,
                    lease_fence,
                }
            }
            MMSG_TARGET_READY => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::TargetReady { move_id, to_epoch }
            }
            MMSG_COMMIT => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                let lease_fence = decode_lease_fence(&mut cursor)?;
                Self::Commit {
                    move_id,
                    to_epoch,
                    lease_fence,
                }
            }
            MMSG_COMMIT_RECEIVED => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::CommitReceived { move_id, to_epoch }
            }
            MMSG_COMMIT_ACK => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::CommitAck { move_id, to_epoch }
            }
            MMSG_ABORT => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let r_len =
                    u32::from_le_bytes(take_fixed_wire::<4>(&mut cursor, "reason_len")?) as usize;
                if r_len > MAX_REASON_BYTES {
                    return Err(MigrationError::Protocol(format!(
                        "abort reason length {r_len} exceeds limit {MAX_REASON_BYTES}"
                    )));
                }
                let r_slice = take_slice_wire(&mut cursor, r_len, "abort reason")?;
                let reason = String::from_utf8(r_slice.to_vec()).map_err(|_| {
                    MigrationError::Protocol("abort reason is not valid UTF-8".into())
                })?;
                Self::Abort { move_id, reason }
            }
            other => {
                return Err(MigrationError::Protocol(format!(
                    "unknown migration message tag {other}"
                )));
            }
        };

        if !cursor.is_empty() {
            return Err(MigrationError::Protocol(format!(
                "trailing {} bytes after migration message",
                cursor.len()
            )));
        }
        Ok(msg)
    }
}

fn encode_lease_fence(out: &mut Vec<u8>, fence: &MigrationLeaseFence) {
    out.extend_from_slice(&fence.lease_term.0.to_le_bytes());
    out.extend_from_slice(&fence.leader_term.0.to_le_bytes());
    out.extend_from_slice(&fence.expires_at_ns.to_le_bytes());
    out.push(u8::from(fence.revoked));
}

fn decode_lease_fence(cursor: &mut &[u8]) -> Result<MigrationLeaseFence, MigrationError> {
    let lease_term = LeaseTerm(u64::from_le_bytes(take_fixed_wire::<8>(
        cursor,
        "lease_fence.lease_term",
    )?));
    let leader_term = LeaderTerm(u64::from_le_bytes(take_fixed_wire::<8>(
        cursor,
        "lease_fence.leader_term",
    )?));
    let expires_at_ns =
        u64::from_le_bytes(take_fixed_wire::<8>(cursor, "lease_fence.expires_at_ns")?);
    let revoked_byte = take_fixed_wire::<1>(cursor, "lease_fence.revoked")?[0];
    let revoked = match revoked_byte {
        0 => false,
        1 => true,
        other => {
            return Err(MigrationError::Protocol(format!(
                "invalid lease_fence.revoked flag {other}"
            )));
        }
    };
    Ok(MigrationLeaseFence {
        lease_term,
        leader_term,
        expires_at_ns,
        revoked,
    })
}

fn take_fixed_wire<const N: usize>(
    cursor: &mut &[u8],
    field: &str,
) -> Result<[u8; N], MigrationError> {
    if cursor.len() < N {
        return Err(MigrationError::Protocol(format!(
            "truncated migration frame while reading {field} (need {N} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(N);
    *cursor = rest;
    let mut out = [0u8; N];
    out.copy_from_slice(head);
    Ok(out)
}

fn take_slice_wire<'a>(
    cursor: &mut &'a [u8],
    len: usize,
    field: &str,
) -> Result<&'a [u8], MigrationError> {
    if cursor.len() < len {
        return Err(MigrationError::Protocol(format!(
            "truncated migration frame while reading {field} (need {len} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(head)
}

/// Transport abstraction for exchanging framed L1 [`MigrationMessage`]s between
/// source and target wardens/workers.
pub trait MigrationTransport {
    /// Send one serialized binary frame.
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), MigrationError>;

    /// Receive one serialized binary frame.
    fn recv_frame(&mut self) -> Result<Vec<u8>, MigrationError>;

    /// Encode and send a typed [`MigrationMessage`].
    fn send_message(&mut self, msg: &MigrationMessage) -> Result<(), MigrationError> {
        let bytes = msg.encode()?;
        self.send_frame(&bytes)
    }

    /// Receive and decode a typed [`MigrationMessage`].
    fn recv_message(&mut self) -> Result<MigrationMessage, MigrationError> {
        let bytes = self.recv_frame()?;
        MigrationMessage::decode(&bytes)
    }

    /// Close this endpoint so the peer observes EOF promptly.
    fn close(&mut self) {}
}

/// Deterministic in-memory bidirectional [`MigrationTransport`] backed by `mpsc` channels.
pub struct InMemoryMigrationTransport {
    tx: Option<mpsc::Sender<Vec<u8>>>,
    rx: Option<mpsc::Receiver<Vec<u8>>>,
}

impl InMemoryMigrationTransport {
    /// Create a connected `(source_end, target_end)` transport pair.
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

impl MigrationTransport for InMemoryMigrationTransport {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), MigrationError> {
        if payload.len() > MAX_MIGRATION_FRAME_BYTES {
            return Err(MigrationError::Protocol(format!(
                "migration frame exceeds max size: {} > {MAX_MIGRATION_FRAME_BYTES}",
                payload.len()
            )));
        }
        let Some(tx) = self.tx.as_ref() else {
            return Err(MigrationError::Transport(
                "in-memory migration channel closed".into(),
            ));
        };
        tx.send(payload.to_vec()).map_err(|_| {
            MigrationError::Transport("peer closed in-memory migration channel".into())
        })
    }

    fn recv_frame(&mut self) -> Result<Vec<u8>, MigrationError> {
        let Some(rx) = self.rx.as_ref() else {
            return Err(MigrationError::Transport(
                "in-memory migration channel closed".into(),
            ));
        };
        rx.recv().map_err(|_| {
            MigrationError::Transport("peer closed in-memory migration channel".into())
        })
    }

    fn close(&mut self) {
        self.tx = None;
        self.rx = None;
    }
}

/// Deterministic crash- and fault-injection points covering every pre-commit,
/// fencing, and post-commit boundary of the L1 live-migration protocol.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MigrationCrashPoint {
    SourceBeforePrepare,
    TargetBeforePrepareAck,
    SourceBeforeFreeze,
    TargetBeforeReady,
    TargetAfterReadyBeforeCommit,
    SourceAfterSendCommitBeforeAck,
    TargetAfterCommitBeforeAck,
    LeaseExpiredBeforeCommit,
    LeaderChangedMidMove,
}

impl MigrationCrashPoint {
    /// Complete list of all 9 crash/fault injection points for exhaustive tests.
    pub const ALL: [Self; 9] = [
        Self::SourceBeforePrepare,
        Self::TargetBeforePrepareAck,
        Self::SourceBeforeFreeze,
        Self::TargetBeforeReady,
        Self::TargetAfterReadyBeforeCommit,
        Self::SourceAfterSendCommitBeforeAck,
        Self::TargetAfterCommitBeforeAck,
        Self::LeaseExpiredBeforeCommit,
        Self::LeaderChangedMidMove,
    ];

    /// Returns `true` if this crash occurs strictly AFTER `CommitReceived` (so
    /// Target owns the sandbox and Source MUST NOT thaw).
    pub const fn is_post_commit(self) -> bool {
        matches!(
            self,
            Self::SourceAfterSendCommitBeforeAck | Self::TargetAfterCommitBeforeAck
        )
    }

    /// Returns `true` if this point injects a cluster fencing failure (lease expiry
    /// or leader change mid-move) where neither side may commit or resume.
    pub const fn is_fence_failure(self) -> bool {
        matches!(
            self,
            Self::LeaseExpiredBeforeCommit | Self::LeaderChangedMidMove
        )
    }
}

/// Thread-safe crash/fault injector for L1 live migration tests.
#[derive(Clone, Debug, Default)]
pub struct MigrationCrashInjector {
    armed: Option<MigrationCrashPoint>,
    triggered: Arc<Mutex<Vec<MigrationCrashPoint>>>,
}

impl MigrationCrashInjector {
    /// No-op injector for production migrations.
    pub fn none() -> Self {
        Self::default()
    }

    /// Arm a deterministic fault at `point`.
    pub fn at(point: MigrationCrashPoint) -> Self {
        Self {
            armed: Some(point),
            triggered: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Check whether `point` is armed; if so, record it and return `Err(InjectedCrash)`.
    pub fn check(&self, point: MigrationCrashPoint) -> Result<(), MigrationError> {
        if self.armed == Some(point) {
            self.triggered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(point);
            return Err(MigrationError::InjectedCrash(point));
        }
        Ok(())
    }

    /// Return `true` if `point` is armed and record it without returning an error
    /// (used for fence-mutation points like `LeaseExpiredBeforeCommit`).
    pub fn trigger_if_armed(&self, point: MigrationCrashPoint) -> bool {
        if self.armed == Some(point) {
            self.triggered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(point);
            return true;
        }
        false
    }

    /// Return all crash points triggered during execution.
    pub fn triggered(&self) -> Vec<MigrationCrashPoint> {
        self.triggered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}
