//! Switch-wide two-phase blue-green live self-upgrade over Unix domain sockets
//! (`SCM_RIGHTS` + `SO_PEERCRED`, Roadmap Step 10 / M8).
//!
//! Allows a running [`Switch`](crate::Switch) to hand over all live sandboxes — their
//! [`SharedMemNicPort`](crate::SharedMemNicPort) shared-memory rings, monotonic
//! `VirtNicFrameHeader::seq`, registration metadata, egress policy, learned DNS/flow
//! [`crate::ExportedSandboxState`], lease deadlines, and [`crate::LocationCache`] entries — to a
//! standby [`Switch`](crate::Switch) with:
//! - **Zero dropped or replayed frames** on commit while wardens stay running and untouched;
//! - **Zero shared-memory writes** on abort/rollback;
//! - **Fail-closed authentication**: `SO_PEERCRED` peer UID verification plus constant-time
//!   HMAC-SHA256 (`ring::hmac`) over both Phase 1 prepare and Phase 2 commit messages using
//!   `SwitchConfig::policy_token_key`.

mod sender;
mod standby;
mod wire;

#[cfg(test)]
mod tests;

use std::fmt;
use std::os::fd::BorrowedFd;

use rvisor_protocol::JobId;
use rvisor_ring::{PeerCred, RingError, peer_cred};

use crate::shm_nic::ShmNicError;
use crate::switch::SwitchError;

pub use standby::{ImportAnchor, ImportedSwitch, LeftOutJob, StandbySwitch};
pub use wire::{decode_egress_policy, encode_egress_policy};

/// Wire magic bytes for switch live-upgrade control messages (`"RVSU"`).
pub const SWITCH_UPGRADE_MAGIC: [u8; 4] = *b"RVSU";

/// Wire protocol version for switch live-upgrade control messages.
///
/// Version 9 has the bytes of version 8. It exists because the worker's rule for a sandbox's
/// home network changed from its tenant's id to `JobId::private_network_id`: a switch that
/// holds sandboxes registered under the old rule must not hand them to one that registers
/// under the new, where a tenant's id can equal another job's own.
///
/// Version 10 adds each sandbox's registration generation to its prepare and commit records.
pub const SWITCH_UPGRADE_VERSION: u16 = 10;

/// Peer credential policy enforced on the Unix domain socket during switch live upgrade.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum UpgradePeerPolicy {
    /// Require the peer's kernel-authenticated UID (`SO_PEERCRED`) to match this process's UID.
    #[default]
    SameUid,
    /// Require the peer's kernel-authenticated UID to equal the specified UID.
    ExactUid(u32),
    /// Accept any peer UID (relying on socket permissions and HMAC-SHA256 authentication).
    AnyPeer,
}

/// Errors returned by switch live self-upgrade operations.
#[derive(Debug)]
pub enum SwitchUpgradeError {
    /// Shared-memory NIC handover error.
    ShmNic(ShmNicError),
    /// Underlying `rvisor-ring` fd-passing or peer-credential error.
    Ring(RingError),
    /// Target switch construction or sandbox registration error.
    Switch(SwitchError),
    /// Peer UID did not satisfy [`UpgradePeerPolicy`].
    UnauthorizedPeer { peer: PeerCred, expected_uid: u32 },
    /// HMAC-SHA256 verification failed on a prepare or commit bundle.
    AuthFailed,
    /// Malformed, truncated, or out-of-bounds upgrade wire message.
    InvalidWire(&'static str),
    /// Unsupported upgrade wire protocol version.
    UnsupportedVersion(u16),
    /// A committed sandbox had no prepared handover state from Phase 1 (for example, it was
    /// registered on the active switch after the prepare). Reported per-job in
    /// [`ImportedSwitch::left_out`].
    SandboxMismatch(JobId),
    /// The sandbox was registered again between the prepare and the commit. Reported per-job in
    /// [`ImportedSwitch::left_out`].
    RegistrationSuperseded(JobId),
    /// A prepared sandbox is registered on a home network that is not its job's own.
    HomeNetworkMismatch { job_id: JobId, network_id: u64 },
}

impl fmt::Display for SwitchUpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShmNic(e) => write!(f, "switch upgrade SHM NIC error: {e}"),
            Self::Ring(e) => write!(f, "switch upgrade ring/fdpass error: {e}"),
            Self::Switch(e) => write!(f, "switch upgrade switch error: {e}"),
            Self::UnauthorizedPeer { peer, expected_uid } => write!(
                f,
                "unauthorized upgrade peer uid={} (pid={}); expected uid={expected_uid}",
                peer.uid, peer.pid
            ),
            Self::AuthFailed => write!(f, "switch upgrade HMAC authentication failed"),
            Self::InvalidWire(msg) => write!(f, "invalid switch upgrade wire payload: {msg}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported switch upgrade protocol version: {v}")
            }
            Self::SandboxMismatch(id) => write!(
                f,
                "switch upgrade commit sandbox {}-{} missing prepared handover state",
                id.shard, id.sequence
            ),
            Self::RegistrationSuperseded(id) => write!(
                f,
                "switch upgrade commit sandbox {}-{} was registered again after the prepare",
                id.shard, id.sequence
            ),
            Self::HomeNetworkMismatch { job_id, network_id } => write!(
                f,
                "switch upgrade refused: sandbox {}-{} is on home network {network_id}, not its job's own; drain the old worker and restart it",
                job_id.shard, job_id.sequence
            ),
        }
    }
}

impl std::error::Error for SwitchUpgradeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ShmNic(e) => Some(e),
            Self::Ring(e) => Some(e),
            Self::Switch(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ShmNicError> for SwitchUpgradeError {
    fn from(err: ShmNicError) -> Self {
        Self::ShmNic(err)
    }
}

impl From<RingError> for SwitchUpgradeError {
    fn from(err: RingError) -> Self {
        Self::Ring(err)
    }
}

impl From<SwitchError> for SwitchUpgradeError {
    fn from(err: SwitchError) -> Self {
        Self::Switch(err)
    }
}

/// Summary returned by [`crate::Switch::send_upgrade_prepare`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UpgradePrepareSummary {
    pub sandbox_count: usize,
    pub shm_port_count: usize,
    pub location_count: usize,
}

/// Summary returned by [`crate::Switch::commit_upgrade_handover`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UpgradeCommitSummary {
    pub sandbox_count: usize,
    pub shm_port_count: usize,
    pub location_count: usize,
}

// ============================================================================
// Peer Credential Verification (100% Safe Rust via `SO_PEERCRED`)
// ============================================================================

pub(super) fn verify_peer_cred(
    sock: BorrowedFd<'_>,
    policy: UpgradePeerPolicy,
) -> Result<PeerCred, SwitchUpgradeError> {
    let cred = peer_cred(sock)?;
    match policy {
        UpgradePeerPolicy::SameUid => {
            let expected_uid = rustix::process::getuid().as_raw();
            if cred.uid != expected_uid {
                return Err(SwitchUpgradeError::UnauthorizedPeer {
                    peer: cred,
                    expected_uid,
                });
            }
        }
        UpgradePeerPolicy::ExactUid(expected_uid) => {
            if cred.uid != expected_uid {
                return Err(SwitchUpgradeError::UnauthorizedPeer {
                    peer: cred,
                    expected_uid,
                });
            }
        }
        UpgradePeerPolicy::AnyPeer => {}
    }
    Ok(cred)
}
