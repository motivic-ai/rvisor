//! Worker live-upgrade state machine enum and deterministic binary handover wire types.

use std::collections::HashSet;

use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, WorkerId};

use super::UpgradeError;

/// Magic header for binary-encoded [`HandoverEnvelope`] payloads.
pub const HANDOVER_ENVELOPE_MAGIC: [u8; 4] = *b"RVWU";

/// Magic header for binary-encoded [`HandoverAck`] payloads.
pub const HANDOVER_ACK_MAGIC: [u8; 4] = *b"RVWA";

/// Binary wire format version for [`HandoverEnvelope`] and [`HandoverAck`].
pub const HANDOVER_FORMAT_VERSION: u16 = 1;

/// Maximum number of job records accepted in a single [`HandoverEnvelope`].
pub const MAX_HANDOVER_JOBS: usize = 16_384;

/// Maximum total file descriptors transferred in a single worker handover.
pub const MAX_HANDOVER_FDS: usize = 4096;

/// Maximum serialized [`HandoverEnvelope`] size in bytes (4 MiB).
pub const MAX_HANDOVER_ENVELOPE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum serialized [`HandoverAck`] size in bytes (64 KiB).
pub const MAX_HANDOVER_ACK_BYTES: usize = 64 * 1024;

/// Maximum file descriptors sent per `SCM_RIGHTS` ancillary batch (well below Linux's
/// `SCM_MAX_FD = 253`).
pub const MAX_FDS_PER_BATCH: usize = 64;

const ENVELOPE_HEADER_LEN: usize = 4 + 2 + 8 + 8 + 8 + 8 + 2 + 2 + 4;
const JOB_RECORD_WIRE_LEN: usize = JobId::WIRE_LEN + 4 + 8 + 1 + 4 + 2;
const ACK_HEADER_LEN: usize = 4 + 2 + 1;
const ACK_TAG_ACCEPTED: u8 = 1;
const ACK_TAG_REJECTED: u8 = 2;

/// Lifecycle state of the active worker's live self-upgrade coordinator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WorkerUpgradeState {
    /// Normal serving mode.
    Active,
    /// Handover to standby is in progress; rollback to `Active` is still atomic.
    Upgrading,
    /// Standby acknowledged (`HandoverAck::Accepted`) and now owns the listeners and jobs.
    HandedOff,
}

/// Per-job state serialized in [`HandoverEnvelope`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverJobRecord {
    pub job_id: JobId,
    pub attempt: u32,
    pub epoch: u64,
    pub runtime_is_bare: bool,
    pub warden_pid: u32,
    /// Number of transferred file descriptors belonging to this job (e.g., control socket +
    /// optional console/switch FDs).
    pub fd_count: u16,
}

/// Complete worker state transferred to a standby worker during live self-upgrade.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverEnvelope {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub highest_leader_term: LeaderTerm,
    pub worker_binary_version: u64,
    pub listen_fd_count: u16,
    pub standby_switch_fd_count: u16,
    pub jobs: Vec<HandoverJobRecord>,
}

impl HandoverEnvelope {
    /// Compute the total number of transferred FDs declared by this envelope and enforce
    /// [`MAX_HANDOVER_FDS`].
    pub fn expected_fd_count(&self) -> Result<usize, UpgradeError> {
        let mut total = usize::from(self.listen_fd_count)
            .checked_add(usize::from(self.standby_switch_fd_count))
            .ok_or_else(|| UpgradeError::Protocol("handover FD count overflow".into()))?;
        for job in &self.jobs {
            total = total
                .checked_add(usize::from(job.fd_count))
                .ok_or_else(|| UpgradeError::Protocol("handover FD count overflow".into()))?;
        }
        if total > MAX_HANDOVER_FDS {
            return Err(UpgradeError::Protocol(format!(
                "handover FD count {total} exceeds MAX_HANDOVER_FDS ({MAX_HANDOVER_FDS})"
            )));
        }
        Ok(total)
    }

    /// Encode this envelope into a deterministic little-endian binary representation.
    pub fn encode(&self) -> Result<Vec<u8>, UpgradeError> {
        if self.jobs.len() > MAX_HANDOVER_JOBS {
            return Err(UpgradeError::Protocol(format!(
                "handover job count {} exceeds MAX_HANDOVER_JOBS ({MAX_HANDOVER_JOBS})",
                self.jobs.len()
            )));
        }
        let _ = self.expected_fd_count()?;

        let total_len = ENVELOPE_HEADER_LEN
            .checked_add(
                self.jobs
                    .len()
                    .checked_mul(JOB_RECORD_WIRE_LEN)
                    .ok_or_else(|| {
                        UpgradeError::Protocol("handover envelope length overflow".into())
                    })?,
            )
            .ok_or_else(|| UpgradeError::Protocol("handover envelope length overflow".into()))?;
        if total_len > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(UpgradeError::Protocol(format!(
                "handover envelope length {total_len} exceeds max ({MAX_HANDOVER_ENVELOPE_BYTES})"
            )));
        }

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&HANDOVER_ENVELOPE_MAGIC);
        out.extend_from_slice(&HANDOVER_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&self.worker_id.to_le_bytes());
        out.extend_from_slice(&self.lease_term.0.to_le_bytes());
        out.extend_from_slice(&self.highest_leader_term.0.to_le_bytes());
        out.extend_from_slice(&self.worker_binary_version.to_le_bytes());
        out.extend_from_slice(&self.listen_fd_count.to_le_bytes());
        out.extend_from_slice(&self.standby_switch_fd_count.to_le_bytes());
        out.extend_from_slice(&(self.jobs.len() as u32).to_le_bytes());

        for job in &self.jobs {
            out.extend_from_slice(&job.job_id.to_le_bytes());
            out.extend_from_slice(&job.attempt.to_le_bytes());
            out.extend_from_slice(&job.epoch.to_le_bytes());
            out.push(u8::from(job.runtime_is_bare));
            out.extend_from_slice(&job.warden_pid.to_le_bytes());
            out.extend_from_slice(&job.fd_count.to_le_bytes());
        }

        Ok(out)
    }

    /// Decode a binary-encoded [`HandoverEnvelope`], enforcing magic, version, exact length,
    /// and bounded job/FD counts.
    pub fn decode(bytes: &[u8]) -> Result<Self, UpgradeError> {
        if bytes.len() < ENVELOPE_HEADER_LEN {
            return Err(UpgradeError::Protocol(format!(
                "handover envelope too short: {} < {ENVELOPE_HEADER_LEN}",
                bytes.len()
            )));
        }
        if bytes.len() > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(UpgradeError::Protocol(format!(
                "handover envelope too large: {} > {MAX_HANDOVER_ENVELOPE_BYTES}",
                bytes.len()
            )));
        }

        let magic: [u8; 4] = bytes[0..4].try_into().expect("slice length checked");
        if magic != HANDOVER_ENVELOPE_MAGIC {
            return Err(UpgradeError::Protocol(format!(
                "invalid handover envelope magic: {magic:?}"
            )));
        }

        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != HANDOVER_FORMAT_VERSION {
            return Err(UpgradeError::Protocol(format!(
                "unsupported handover envelope version: {version}"
            )));
        }

        let worker_id = u64::from_le_bytes(bytes[6..14].try_into().expect("8 bytes"));
        let lease_term = LeaseTerm(u64::from_le_bytes(
            bytes[14..22].try_into().expect("8 bytes"),
        ));
        let highest_leader_term = LeaderTerm(u64::from_le_bytes(
            bytes[22..30].try_into().expect("8 bytes"),
        ));
        let worker_binary_version = u64::from_le_bytes(bytes[30..38].try_into().expect("8 bytes"));
        let listen_fd_count = u16::from_le_bytes([bytes[38], bytes[39]]);
        let standby_switch_fd_count = u16::from_le_bytes([bytes[40], bytes[41]]);
        let job_count = u32::from_le_bytes(bytes[42..46].try_into().expect("4 bytes")) as usize;

        if job_count > MAX_HANDOVER_JOBS {
            return Err(UpgradeError::Protocol(format!(
                "handover job count {job_count} exceeds MAX_HANDOVER_JOBS ({MAX_HANDOVER_JOBS})"
            )));
        }

        let expected_len = ENVELOPE_HEADER_LEN
            .checked_add(job_count.checked_mul(JOB_RECORD_WIRE_LEN).ok_or_else(|| {
                UpgradeError::Protocol("handover job table length overflow".into())
            })?)
            .ok_or_else(|| UpgradeError::Protocol("handover envelope length overflow".into()))?;
        if bytes.len() != expected_len {
            return Err(UpgradeError::Protocol(format!(
                "handover envelope length mismatch: expected {expected_len}, got {}",
                bytes.len()
            )));
        }

        let mut jobs = Vec::with_capacity(job_count);
        let mut cursor = ENVELOPE_HEADER_LEN;
        for _ in 0..job_count {
            let job_id = JobId::from_le_bytes(
                bytes[cursor..cursor + JobId::WIRE_LEN]
                    .try_into()
                    .expect("10 bytes"),
            );
            cursor += JobId::WIRE_LEN;
            let attempt = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().expect("4"));
            cursor += 4;
            let epoch = u64::from_le_bytes(bytes[cursor..cursor + 8].try_into().expect("8"));
            cursor += 8;
            let runtime_is_bare = match bytes[cursor] {
                0 => false,
                1 => true,
                other => {
                    return Err(UpgradeError::Protocol(format!(
                        "invalid runtime_is_bare flag byte: {other}"
                    )));
                }
            };
            cursor += 1;
            let warden_pid = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().expect("4"));
            cursor += 4;
            let fd_count = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]);
            cursor += 2;
            jobs.push(HandoverJobRecord {
                job_id,
                attempt,
                epoch,
                runtime_is_bare,
                warden_pid,
                fd_count,
            });
        }

        let envelope = Self {
            worker_id,
            lease_term,
            highest_leader_term,
            worker_binary_version,
            listen_fd_count,
            standby_switch_fd_count,
            jobs,
        };
        let _ = envelope.expected_fd_count()?;
        Ok(envelope)
    }
}

/// Extract the set of [`JobId`]s carried in `envelope`.
pub fn handover_job_ids(envelope: &HandoverEnvelope) -> HashSet<JobId> {
    envelope.jobs.iter().map(|j| j.job_id).collect()
}

/// Atomic commit/reject reply sent by the standby worker after validating the handover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandoverAck {
    /// Standby has installed all transferred FDs and taken ownership.
    Accepted {
        standby_pid: u32,
        standby_version: u64,
    },
    /// Standby refused the handover; active worker must roll back to `Active`.
    Rejected { reason: String },
}

impl HandoverAck {
    /// Encode this acknowledgment into its binary wire format (`b"RVWA"`).
    pub fn encode(&self) -> Result<Vec<u8>, UpgradeError> {
        let mut out = Vec::new();
        out.extend_from_slice(&HANDOVER_ACK_MAGIC);
        out.extend_from_slice(&HANDOVER_FORMAT_VERSION.to_le_bytes());
        match self {
            Self::Accepted {
                standby_pid,
                standby_version,
            } => {
                out.push(ACK_TAG_ACCEPTED);
                out.extend_from_slice(&standby_pid.to_le_bytes());
                out.extend_from_slice(&standby_version.to_le_bytes());
            }
            Self::Rejected { reason } => {
                let reason_bytes = reason.as_bytes();
                let total_len = ACK_HEADER_LEN + 4 + reason_bytes.len();
                if total_len > MAX_HANDOVER_ACK_BYTES {
                    return Err(UpgradeError::Protocol(format!(
                        "handover rejection reason too large: {total_len} > {MAX_HANDOVER_ACK_BYTES}"
                    )));
                }
                out.push(ACK_TAG_REJECTED);
                out.extend_from_slice(&(reason_bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(reason_bytes);
            }
        }
        Ok(out)
    }

    /// Decode a binary-encoded [`HandoverAck`].
    pub fn decode(bytes: &[u8]) -> Result<Self, UpgradeError> {
        if bytes.len() < ACK_HEADER_LEN {
            return Err(UpgradeError::Protocol(format!(
                "handover ack too short: {} < {ACK_HEADER_LEN}",
                bytes.len()
            )));
        }
        if bytes.len() > MAX_HANDOVER_ACK_BYTES {
            return Err(UpgradeError::Protocol(format!(
                "handover ack too large: {} > {MAX_HANDOVER_ACK_BYTES}",
                bytes.len()
            )));
        }

        let magic: [u8; 4] = bytes[0..4].try_into().expect("4 bytes");
        if magic != HANDOVER_ACK_MAGIC {
            return Err(UpgradeError::Protocol(format!(
                "invalid handover ack magic: {magic:?}"
            )));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != HANDOVER_FORMAT_VERSION {
            return Err(UpgradeError::Protocol(format!(
                "unsupported handover ack version: {version}"
            )));
        }

        match bytes[6] {
            ACK_TAG_ACCEPTED => {
                let expected = ACK_HEADER_LEN + 4 + 8;
                if bytes.len() != expected {
                    return Err(UpgradeError::Protocol(format!(
                        "accepted ack length mismatch: expected {expected}, got {}",
                        bytes.len()
                    )));
                }
                let standby_pid = u32::from_le_bytes(bytes[7..11].try_into().expect("4"));
                let standby_version = u64::from_le_bytes(bytes[11..19].try_into().expect("8"));
                Ok(Self::Accepted {
                    standby_pid,
                    standby_version,
                })
            }
            ACK_TAG_REJECTED => {
                if bytes.len() < ACK_HEADER_LEN + 4 {
                    return Err(UpgradeError::Protocol(
                        "rejected ack missing reason length".into(),
                    ));
                }
                let reason_len =
                    u32::from_le_bytes(bytes[7..11].try_into().expect("4 bytes")) as usize;
                let expected = ACK_HEADER_LEN
                    .checked_add(4)
                    .and_then(|n| n.checked_add(reason_len))
                    .ok_or_else(|| UpgradeError::Protocol("rejected ack length overflow".into()))?;
                if bytes.len() != expected {
                    return Err(UpgradeError::Protocol(format!(
                        "rejected ack length mismatch: expected {expected}, got {}",
                        bytes.len()
                    )));
                }
                let reason = std::str::from_utf8(&bytes[11..expected])
                    .map_err(|e| {
                        UpgradeError::Protocol(format!("invalid UTF-8 in ack reason: {e}"))
                    })?
                    .to_owned();
                Ok(Self::Rejected { reason })
            }
            other => Err(UpgradeError::Protocol(format!(
                "invalid handover ack discriminant: {other}"
            ))),
        }
    }
}
