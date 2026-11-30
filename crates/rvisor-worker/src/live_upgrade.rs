#![forbid(unsafe_code)]

//! Worker live self-upgrade (`U5`) and instant warden binary pickup (`U6`).
//!
//! Implements:
//! - Deterministic per-job host run directories (`<run_root>/jobs/<shard>-<seq>/{warden.sock,staging,nic}`).
//! - Side-by-side `rvisor-worker` live upgrade (`Active -> Upgrading -> HandedOff` with atomic
//!   rollback to `Active`) transferring live listener and warden control FDs over `AF_UNIX`
//!   `SCM_RIGHTS` via safe `rustix` under `#![forbid(unsafe_code)]`.
//! - Fail-closed `SO_PEERCRED` peer UID verification on the standby receiver.
//! - Instant CD pickup of versioned `rvisor-warden-v<N>` binaries and atomic `rvisor-warden`
//!   symlinks via [`WardenBinaryResolver`].

use std::fmt;
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::io::{IoSlice, IoSliceMut, Read, Write};
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

#[cfg(target_os = "linux")]
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, WorkerId};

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

/// Errors returned by worker live-upgrade and warden binary resolution operations.
#[derive(Debug)]
pub enum UpgradeError {
    /// Underlying host I/O or socket error.
    Io(io::Error),
    /// Wire format, framing, or bounds validation error.
    Protocol(String),
    /// Coordinator state machine transition violation.
    InvalidState {
        expected: WorkerUpgradeState,
        actual: WorkerUpgradeState,
    },
    /// Standby worker explicitly rejected the handover.
    Rejected { reason: String },
    /// Standby receiver rejected a peer whose `SO_PEERCRED` UID did not match `geteuid()`.
    PeerAuthFailed { expected_uid: u32, peer_uid: u32 },
    /// No valid `rvisor-warden` binary could be resolved.
    WardenBinaryNotFound(String),
    /// Operation is not supported on the current operating system.
    Unsupported(&'static str),
}

impl fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "live upgrade I/O error: {err}"),
            Self::Protocol(msg) => write!(f, "live upgrade protocol error: {msg}"),
            Self::InvalidState { expected, actual } => {
                write!(
                    f,
                    "invalid worker upgrade state: expected {expected:?}, got {actual:?}"
                )
            }
            Self::Rejected { reason } => write!(f, "standby worker rejected handover: {reason}"),
            Self::PeerAuthFailed {
                expected_uid,
                peer_uid,
            } => write!(
                f,
                "handover peer UID mismatch: expected {expected_uid}, got {peer_uid}"
            ),
            Self::WardenBinaryNotFound(msg) => write!(f, "warden binary resolution failed: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported on this platform: {msg}"),
        }
    }
}

impl std::error::Error for UpgradeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for UpgradeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

// ===========================================================================
// Deterministic Per-Job Run Directory Layout
// ===========================================================================

/// Format a [`JobId`] into its deterministic directory name (`<shard:04x>-<sequence:016x>`).
pub fn format_job_dir_name(job_id: JobId) -> String {
    format!("{:04x}-{:016x}", job_id.shard, job_id.sequence)
}

/// Parse a deterministic job directory name back into a [`JobId`].
///
/// Requires exact fixed-width lowercase hexadecimal `<shard:4>-<sequence:16>` formatting.
pub fn parse_job_dir_name(name: &str) -> Option<JobId> {
    let (shard_hex, seq_hex) = name.split_once('-')?;
    if shard_hex.len() != 4 || seq_hex.len() != 16 {
        return None;
    }
    if !shard_hex
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !seq_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let shard = u16::from_str_radix(shard_hex, 16).ok()?;
    let sequence = u64::from_str_radix(seq_hex, 16).ok()?;
    Some(JobId::new(shard, sequence))
}

/// Deterministic per-job host run directory layout:
/// `<run_root>/jobs/<shard:04x>-<sequence:016x>/{warden.sock,staging,nic,exit.journal}`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobRunLayout {
    job_dir: PathBuf,
}

impl JobRunLayout {
    /// Construct the deterministic layout for `job_id` under `run_root`.
    pub fn for_job(run_root: &Path, job_id: JobId) -> Self {
        let job_dir = run_root.join("jobs").join(format_job_dir_name(job_id));
        Self { job_dir }
    }

    /// Root directory for this job (`<run_root>/jobs/<shard>-<seq>`).
    pub fn job_dir(&self) -> &Path {
        &self.job_dir
    }

    /// Path to the warden control Unix socket (`<job_dir>/warden.sock`).
    pub fn warden_sock(&self) -> PathBuf {
        self.job_dir.join("warden.sock")
    }

    /// Path to the job staging directory (`<job_dir>/staging`).
    pub fn staging_dir(&self) -> PathBuf {
        self.job_dir.join("staging")
    }

    /// Path to the job NIC runtime directory (`<job_dir>/nic`).
    pub fn nic_dir(&self) -> PathBuf {
        self.job_dir.join("nic")
    }

    /// Path to the per-job exit journal file (`<job_dir>/exit.journal`).
    pub fn exit_journal_path(&self) -> PathBuf {
        self.job_dir.join("exit.journal")
    }

    /// Create the job directory and its `staging` and `nic` subdirectories.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.job_dir)?;
        fs::create_dir_all(self.staging_dir())?;
        fs::create_dir_all(self.nic_dir())?;
        Ok(())
    }

    /// Remove the entire job directory tree (succeeds if already absent).
    pub fn remove_all(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.job_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Scan `<run_root>/jobs/` deterministically for valid per-job run directories.
///
/// Entries that are not directories or do not match the canonical `<shard:04x>-<seq:016x>`
/// naming convention are ignored. Returned entries are sorted by [`JobId`].
pub fn scan_job_run_dirs(run_root: &Path) -> io::Result<Vec<(JobId, JobRunLayout)>> {
    let jobs_root = run_root.join("jobs");
    let read_dir = match fs::read_dir(&jobs_root) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut found = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(job_id) = parse_job_dir_name(&name) else {
            continue;
        };
        found.push((
            job_id,
            JobRunLayout {
                job_dir: entry.path(),
            },
        ));
    }

    found.sort_by_key(|(job_id, _)| *job_id);
    Ok(found)
}

// ===========================================================================
// Upgrade State Machine & Binary Handover Wire Types
// ===========================================================================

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

// ===========================================================================
// Linux AF_UNIX SCM_RIGHTS Transfer (Safe rustix, #![forbid(unsafe_code)])
// ===========================================================================

#[cfg(target_os = "linux")]
fn send_batch_with_fds(sock: &UnixStream, fds: &[BorrowedFd<'_>]) -> Result<(), UpgradeError> {
    let hdr = (fds.len() as u32).to_le_bytes();
    let mut offset = 0usize;
    let mut fds_sent = false;
    while offset < hdr.len() {
        let iov = [IoSlice::new(&hdr[offset..])];
        let written = if !fds_sent {
            let mut cmsg_space =
                vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(fds.len()))];
            let mut cmsg_buf = SendAncillaryBuffer::new(&mut cmsg_space);
            if !cmsg_buf.push(SendAncillaryMessage::ScmRights(fds)) {
                return Err(UpgradeError::Protocol(
                    "failed to encode SCM_RIGHTS ancillary buffer".into(),
                ));
            }
            let n = loop {
                match sendmsg(sock, &iov, &mut cmsg_buf, SendFlags::NOSIGNAL) {
                    Ok(n) => break n,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(UpgradeError::Io(io::Error::from(err))),
                }
            };
            fds_sent = true;
            n
        } else {
            let mut empty = SendAncillaryBuffer::default();
            loop {
                match sendmsg(sock, &iov, &mut empty, SendFlags::NOSIGNAL) {
                    Ok(n) => break n,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(UpgradeError::Io(io::Error::from(err))),
                }
            }
        };
        if written == 0 {
            return Err(UpgradeError::Io(io::Error::new(
                io::ErrorKind::WriteZero,
                "peer closed handover Unix socket during SCM_RIGHTS send",
            )));
        }
        offset += written;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn recv_batch_with_fds(
    sock: &UnixStream,
    fds_out: &mut Vec<OwnedFd>,
) -> Result<usize, UpgradeError> {
    let mut hdr = [0u8; 4];
    let mut offset = 0usize;
    let mut batch_fds = Vec::new();
    let mut cmsg_space =
        vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_BATCH))];

    while offset < hdr.len() {
        let res = loop {
            let mut iov = [IoSliceMut::new(&mut hdr[offset..])];
            let mut cmsg_buf = RecvAncillaryBuffer::new(&mut cmsg_space);
            match recvmsg(sock, &mut iov, &mut cmsg_buf, RecvFlags::CMSG_CLOEXEC) {
                Ok(res) => {
                    // Drain ancillary messages immediately so all installed FDs are owned
                    // and closed cleanly on any error path.
                    for msg in cmsg_buf.drain() {
                        if let RecvAncillaryMessage::ScmRights(iter) = msg {
                            for fd in iter {
                                batch_fds.push(fd);
                            }
                        }
                    }
                    if res.flags.contains(ReturnFlags::CTRUNC) {
                        return Err(UpgradeError::Protocol(
                            "recvmsg(SCM_RIGHTS) ancillary data truncated (MSG_CTRUNC)".into(),
                        ));
                    }
                    break res;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(UpgradeError::Io(io::Error::from(err))),
            }
        };
        if res.bytes == 0 {
            return Err(UpgradeError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer closed handover Unix socket during SCM_RIGHTS recv",
            )));
        }
        offset += res.bytes;
    }

    let declared = u32::from_le_bytes(hdr) as usize;
    if declared == 0 || declared > MAX_FDS_PER_BATCH {
        return Err(UpgradeError::Protocol(format!(
            "invalid SCM_RIGHTS batch size: {declared} (max {MAX_FDS_PER_BATCH})"
        )));
    }
    if batch_fds.len() != declared {
        return Err(UpgradeError::Protocol(format!(
            "SCM_RIGHTS batch FD count mismatch: header declared {declared}, received {}",
            batch_fds.len()
        )));
    }

    fds_out.extend(batch_fds);
    Ok(declared)
}

#[cfg(target_os = "linux")]
fn write_length_prefixed(mut sock: &UnixStream, payload: &[u8]) -> Result<(), UpgradeError> {
    let len_bytes = (payload.len() as u32).to_le_bytes();
    sock.write_all(&len_bytes)?;
    sock.write_all(payload)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_length_prefixed(
    mut sock: &UnixStream,
    max_len: usize,
    label: &str,
) -> Result<Vec<u8>, UpgradeError> {
    let mut len_bytes = [0u8; 4];
    sock.read_exact(&mut len_bytes)?;
    let len = u32::from_le_bytes(len_bytes) as usize;
    if len > max_len {
        return Err(UpgradeError::Protocol(format!(
            "{label} frame length {len} exceeds max ({max_len})"
        )));
    }
    let mut buf = vec![0u8; len];
    sock.read_exact(&mut buf)?;
    Ok(buf)
}

/// Send a [`HandoverEnvelope`] and all associated file descriptors over `sock` in bounded
/// `SCM_RIGHTS` batches, then await the standby worker's [`HandoverAck`].
#[cfg(target_os = "linux")]
pub fn send_handover(
    sock: &UnixStream,
    envelope: &HandoverEnvelope,
    fds: &[BorrowedFd<'_>],
) -> Result<HandoverAck, UpgradeError> {
    let expected_fds = envelope.expected_fd_count()?;
    if fds.len() != expected_fds {
        return Err(UpgradeError::Protocol(format!(
            "send_handover FD slice length ({}) does not match envelope expected_fd_count ({expected_fds})",
            fds.len()
        )));
    }

    let env_bytes = envelope.encode()?;
    write_length_prefixed(sock, &env_bytes)?;

    for chunk in fds.chunks(MAX_FDS_PER_BATCH) {
        send_batch_with_fds(sock, chunk)?;
    }

    let ack_bytes = read_length_prefixed(sock, MAX_HANDOVER_ACK_BYTES, "handover ack")?;
    HandoverAck::decode(&ack_bytes)
}

/// Non-Linux stub for [`send_handover`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn send_handover(
    _sock: &UnixStream,
    _envelope: &HandoverEnvelope,
    _fds: &[BorrowedFd<'_>],
) -> Result<HandoverAck, UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

/// Receive a [`HandoverEnvelope`] and its transferred [`OwnedFd`]s on the standby worker.
///
/// Verifies `SO_PEERCRED` against the current process effective UID before reading any
/// handover payload (fail closed on UID mismatch), and receives all FDs with
/// `MSG_CMSG_CLOEXEC`.
#[cfg(target_os = "linux")]
pub fn recv_handover(sock: &UnixStream) -> Result<(HandoverEnvelope, Vec<OwnedFd>), UpgradeError> {
    let peer = rustix::net::sockopt::socket_peercred(sock)
        .map_err(|err| UpgradeError::Io(io::Error::from(err)))?;
    let expected_uid = rustix::process::geteuid();
    if peer.uid != expected_uid {
        return Err(UpgradeError::PeerAuthFailed {
            expected_uid: expected_uid.as_raw(),
            peer_uid: peer.uid.as_raw(),
        });
    }

    let env_bytes = read_length_prefixed(sock, MAX_HANDOVER_ENVELOPE_BYTES, "handover envelope")?;
    let envelope = HandoverEnvelope::decode(&env_bytes)?;
    let expected_fds = envelope.expected_fd_count()?;

    let mut fds = Vec::with_capacity(expected_fds);
    while fds.len() < expected_fds {
        let received = recv_batch_with_fds(sock, &mut fds)?;
        if fds.len() > expected_fds {
            return Err(UpgradeError::Protocol(format!(
                "received more FDs ({}) than envelope declared ({expected_fds}) after batch of {received}",
                fds.len()
            )));
        }
    }

    Ok((envelope, fds))
}

/// Non-Linux stub for [`recv_handover`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn recv_handover(_sock: &UnixStream) -> Result<(HandoverEnvelope, Vec<OwnedFd>), UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

/// Send a [`HandoverAck`] back to the active worker over `sock`.
#[cfg(target_os = "linux")]
pub fn send_handover_ack(sock: &UnixStream, ack: &HandoverAck) -> Result<(), UpgradeError> {
    let ack_bytes = ack.encode()?;
    write_length_prefixed(sock, &ack_bytes)
}

/// Non-Linux stub for [`send_handover_ack`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn send_handover_ack(_sock: &UnixStream, _ack: &HandoverAck) -> Result<(), UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

// ===========================================================================
// Atomic Rollback Upgrade Coordinator
// ===========================================================================

/// Coordinates the active worker's live self-upgrade state machine with atomic rollback.
///
/// State transitions:
/// - `Active -> Upgrading` via [`Self::begin_upgrade`].
/// - `Upgrading -> HandedOff` only upon receiving [`HandoverAck::Accepted`].
/// - `Upgrading -> Active` automatically on [`HandoverAck::Rejected`], I/O error, EOF, or
///   timeout, while the caller's borrowed file descriptors remain open and untouched.
#[derive(Debug)]
pub struct WorkerUpgradeCoordinator {
    state: WorkerUpgradeState,
}

impl Default for WorkerUpgradeCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerUpgradeCoordinator {
    /// Create a new coordinator starting in [`WorkerUpgradeState::Active`].
    pub fn new() -> Self {
        Self {
            state: WorkerUpgradeState::Active,
        }
    }

    /// Return the current upgrade state.
    pub fn state(&self) -> WorkerUpgradeState {
        self.state
    }

    /// Transition `Active -> Upgrading`. Rejects double-upgrade or upgrades after handoff.
    pub fn begin_upgrade(&mut self) -> Result<(), UpgradeError> {
        if self.state != WorkerUpgradeState::Active {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Active,
                actual: self.state,
            });
        }
        self.state = WorkerUpgradeState::Upgrading;
        Ok(())
    }

    /// Explicitly roll back `Upgrading -> Active` if setup fails before [`Self::execute_handover`].
    pub fn abort_upgrade(&mut self) -> Result<(), UpgradeError> {
        if self.state != WorkerUpgradeState::Upgrading {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Upgrading,
                actual: self.state,
            });
        }
        self.state = WorkerUpgradeState::Active;
        Ok(())
    }

    /// Execute the handover over `sock` with `ack_timeout`.
    ///
    /// Transitions to [`WorkerUpgradeState::HandedOff`] if and only if the standby returns
    /// [`HandoverAck::Accepted`]. On [`HandoverAck::Rejected`] or any transport/timeout error,
    /// atomically rolls back to [`WorkerUpgradeState::Active`] and returns `Err(...)`.
    #[cfg(unix)]
    pub fn execute_handover(
        &mut self,
        sock: &UnixStream,
        envelope: &HandoverEnvelope,
        fds: &[BorrowedFd<'_>],
        ack_timeout: Duration,
    ) -> Result<HandoverAck, UpgradeError> {
        if self.state != WorkerUpgradeState::Upgrading {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Upgrading,
                actual: self.state,
            });
        }

        let prev_read = sock.read_timeout().ok().flatten();
        let prev_write = sock.write_timeout().ok().flatten();

        if let Err(err) = sock
            .set_read_timeout(Some(ack_timeout))
            .and_then(|()| sock.set_write_timeout(Some(ack_timeout)))
        {
            let _ = sock.set_read_timeout(prev_read);
            let _ = sock.set_write_timeout(prev_write);
            self.state = WorkerUpgradeState::Active;
            return Err(UpgradeError::Io(err));
        }

        let result = send_handover(sock, envelope, fds);

        let _ = sock.set_read_timeout(prev_read);
        let _ = sock.set_write_timeout(prev_write);

        match result {
            Ok(ack @ HandoverAck::Accepted { .. }) => {
                self.state = WorkerUpgradeState::HandedOff;
                Ok(ack)
            }
            Ok(HandoverAck::Rejected { reason }) => {
                self.state = WorkerUpgradeState::Active;
                Err(UpgradeError::Rejected { reason })
            }
            Err(err) => {
                self.state = WorkerUpgradeState::Active;
                Err(err)
            }
        }
    }
}

// ===========================================================================
// U6: Instant CD Pickup of Versioned Warden Binaries
// ===========================================================================

const WARDEN_CURRENT_NAME: &str = "rvisor-warden";
const WARDEN_VERSION_PREFIX: &str = "rvisor-warden-v";

/// Parse a versioned warden binary filename (`rvisor-warden-v<N>`) into `N`.
fn parse_warden_binary_version(file_name: &str) -> Option<u64> {
    let suffix = file_name.strip_prefix(WARDEN_VERSION_PREFIX)?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u64>().ok()
}

/// Resolves the active `rvisor-warden` binary on every new sandbox spawn (`U6`).
///
/// Supports two atomic CD staging patterns inside `bin_dir`:
/// 1. An atomic `rvisor-warden` symlink pointing to a versioned binary (`rvisor-warden-v<N>`)
///    or regular file. If present, the symlink is authoritative (including rollbacks) and
///    fails closed if dangling or pointing to a non-file target.
/// 2. Direct versioned binaries (`rvisor-warden-v<N>`) when no `rvisor-warden` entry exists,
///    selecting the highest valid `N` that resolves to a regular file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenBinaryResolver {
    bin_dir: PathBuf,
}

impl WardenBinaryResolver {
    /// Create a resolver backed by `bin_dir`.
    pub fn new(bin_dir: impl Into<PathBuf>) -> Self {
        Self {
            bin_dir: bin_dir.into(),
        }
    }

    /// Return the configured binary directory.
    pub fn bin_dir(&self) -> &Path {
        &self.bin_dir
    }

    /// Resolve the current `(binary_version, path)` for a new warden spawn.
    ///
    /// Fails closed if the directory is missing, the `rvisor-warden` symlink is dangling or
    /// points to a non-file target, or no valid `rvisor-warden-v<N>` binary exists.
    pub fn resolve_current(&self) -> Result<(u64, PathBuf), UpgradeError> {
        let current_link = self.bin_dir.join(WARDEN_CURRENT_NAME);
        match fs::symlink_metadata(&current_link) {
            Ok(_) => {
                let resolved = fs::canonicalize(&current_link).map_err(|err| {
                    UpgradeError::WardenBinaryNotFound(format!(
                        "failed to resolve `{}`: {err}",
                        current_link.display()
                    ))
                })?;
                let meta = fs::metadata(&resolved).map_err(|err| {
                    UpgradeError::WardenBinaryNotFound(format!(
                        "failed to stat resolved warden binary `{}`: {err}",
                        resolved.display()
                    ))
                })?;
                if !meta.is_file() {
                    return Err(UpgradeError::WardenBinaryNotFound(format!(
                        "resolved warden target `{}` is not a regular file",
                        resolved.display()
                    )));
                }
                let version = resolved
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(parse_warden_binary_version)
                    .unwrap_or(0);
                return Ok((version, resolved));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(UpgradeError::WardenBinaryNotFound(format!(
                    "cannot inspect `{}`: {err}",
                    current_link.display()
                )));
            }
        }

        let entries = fs::read_dir(&self.bin_dir).map_err(|err| {
            UpgradeError::WardenBinaryNotFound(format!(
                "cannot read warden binary directory `{}`: {err}",
                self.bin_dir.display()
            ))
        })?;

        let mut best: Option<(u64, PathBuf)> = None;
        for entry in entries {
            let entry = entry.map_err(|err| {
                UpgradeError::WardenBinaryNotFound(format!(
                    "error reading warden binary directory `{}`: {err}",
                    self.bin_dir.display()
                ))
            })?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(version) = parse_warden_binary_version(&name) else {
                continue;
            };
            let path = entry.path();
            let meta = match fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if !meta.is_file() {
                continue;
            }
            if best.as_ref().is_none_or(|(best_v, _)| version > *best_v) {
                best = Some((version, path));
            }
        }

        best.ok_or_else(|| {
            UpgradeError::WardenBinaryNotFound(format!(
                "no valid `rvisor-warden` or `rvisor-warden-v<N>` binary found in `{}`",
                self.bin_dir.display()
            ))
        })
    }
}
