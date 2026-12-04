use std::fmt;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::host;
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};

use super::MigrationCrashPoint;
use crate::error::SnapshotError;

/// Structured error type for M11 L1 live-migration protocol operations.
#[derive(Debug)]
pub enum MigrationError {
    /// Wire framing or codec validation failed.
    Protocol(String),
    /// Underlying transport I/O or peer disconnect error.
    Transport(String),
    /// Illegal state machine transition attempted.
    InvalidTransition {
        from: MigrationPhase,
        to: MigrationPhase,
    },
    /// Monotonic epoch transition violated (`to_epoch != from_epoch + 1`).
    InvalidEpochTransition {
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
    },
    /// Stale placement epoch rejected by fence.
    StalePlacementEpoch {
        expected_min: PlacementEpoch,
        actual: PlacementEpoch,
    },
    /// Move ID mismatch on a protocol reply or commit.
    MoveIdMismatch { expected: u64, actual: u64 },
    /// Job ID mismatch between `PrepareIntent` and `FreezeAndManifest`.
    JobIdMismatch { expected: JobId, actual: JobId },
    /// Target host CPU features are not compatible with source `cpu_fingerprint`.
    IncompatibleCpu(String),
    /// Worker lease expired or was revoked before commit.
    LeaseExpired,
    /// Consensus leader term changed mid-move; move must be fenced.
    LeaderChanged {
        expected: LeaderTerm,
        actual: LeaderTerm,
    },
    /// Peer aborted the migration before commit.
    AbortedByPeer(String),
    /// Manifest or residue tracker error.
    Snapshot(SnapshotError),
    /// Source or target callback failure.
    Callback(String),
    /// Deterministic crash injected via [`MigrationCrashInjector`].
    InjectedCrash(MigrationCrashPoint),
}

impl From<SnapshotError> for MigrationError {
    fn from(err: SnapshotError) -> Self {
        Self::Snapshot(err)
    }
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(msg) => write!(f, "migration protocol error: {msg}"),
            Self::Transport(msg) => write!(f, "migration transport error: {msg}"),
            Self::InvalidTransition { from, to } => {
                write!(f, "illegal migration phase transition: {from:?} -> {to:?}")
            }
            Self::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            } => write!(
                f,
                "invalid epoch transition: expected to_epoch == from_epoch + 1, got {} -> {}",
                from_epoch.0, to_epoch.0
            ),
            Self::StalePlacementEpoch {
                expected_min,
                actual,
            } => write!(
                f,
                "stale placement epoch: got {}, minimum required is {}",
                actual.0, expected_min.0
            ),
            Self::MoveIdMismatch { expected, actual } => {
                write!(f, "move_id mismatch: expected {expected}, got {actual}")
            }
            Self::JobIdMismatch { expected, actual } => {
                write!(f, "job_id mismatch: expected {expected:?}, got {actual:?}")
            }
            Self::IncompatibleCpu(reason) => {
                write!(f, "incompatible target CPU for migration: {reason}")
            }
            Self::LeaseExpired => write!(f, "migration lease fence expired or revoked"),
            Self::LeaderChanged { expected, actual } => write!(
                f,
                "leader term changed mid-migration: expected {}, actual {}",
                expected.0, actual.0
            ),
            Self::AbortedByPeer(reason) => write!(f, "migration aborted by peer: {reason}"),
            Self::Snapshot(err) => write!(f, "migration snapshot/manifest error: {err}"),
            Self::Callback(msg) => write!(f, "migration callback error: {msg}"),
            Self::InjectedCrash(point) => write!(f, "injected migration crash at {point:?}"),
        }
    }
}

impl std::error::Error for MigrationError {}

/// Lease and leader fencing token carried in `FreezeAndManifest` and `Commit`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MigrationLeaseFence {
    /// Worker membership lease term.
    pub lease_term: LeaseTerm,
    /// Log-shard consensus leader term.
    pub leader_term: LeaderTerm,
    /// Monotonic expiration timestamp in nanoseconds (`host().monotonic_nanos()`).
    pub expires_at_ns: u64,
    /// Whether this lease has been explicitly revoked.
    pub revoked: bool,
}

impl MigrationLeaseFence {
    /// Construct an active fence with the given terms and monotonic expiration timestamp.
    pub const fn new(lease_term: LeaseTerm, leader_term: LeaderTerm, expires_at_ns: u64) -> Self {
        Self {
            lease_term,
            leader_term,
            expires_at_ns,
            revoked: false,
        }
    }

    /// Returns `true` if the fence is neither revoked nor past `now_ns`.
    #[inline]
    pub const fn is_valid_at(&self, now_ns: u64) -> bool {
        !self.revoked && now_ns < self.expires_at_ns
    }
}

/// Shared cluster/worker fence state validated at `PrepareIntent`, `FreezeAndManifest`,
/// and `Commit` boundaries.
#[derive(Clone, Debug)]
pub struct MigrationFenceAuthority {
    inner: Arc<Mutex<FenceAuthorityInner>>,
}

#[derive(Debug)]
struct FenceAuthorityInner {
    min_placement_epoch: PlacementEpoch,
    commit_in_progress: Option<PlacementEpoch>,
    current_leader_term: LeaderTerm,
    min_lease_term: LeaseTerm,
    lease_revoked: bool,
    lease_expires_at_ns: u64,
}

/// RAII guard for a two-phase placement-epoch commit on [`MigrationFenceAuthority`].
///
/// Acquired by [`MigrationFenceAuthority::try_begin_commit_epoch`] before sending
/// `CommitReceived`. While held, `commit_in_progress` fences any concurrent commit
/// attempt without prematurely advancing `min_placement_epoch`.
///
/// Calling [`Self::commit`] advances `min_placement_epoch` to `to_epoch` and clears
/// `commit_in_progress`. Dropping the guard without calling [`Self::commit`] clears
/// `commit_in_progress` and leaves `min_placement_epoch` unchanged so a retry of
/// `from_epoch -> to_epoch` can succeed.
#[must_use = "call commit() after CommitReceived succeeds, or drop to roll back"]
#[derive(Debug)]
pub struct CommitEpochGuard<'a> {
    authority: &'a MigrationFenceAuthority,
    to_epoch: PlacementEpoch,
    committed: bool,
}

impl CommitEpochGuard<'_> {
    /// Finalize the epoch transition, advancing `min_placement_epoch` to `to_epoch`
    /// and clearing `commit_in_progress`.
    pub fn commit(mut self) {
        let mut g = self
            .authority
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.to_epoch > g.min_placement_epoch {
            g.min_placement_epoch = self.to_epoch;
        }
        g.commit_in_progress = None;
        self.committed = true;
    }
}

impl Drop for CommitEpochGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let mut g = self
                .authority
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if g.commit_in_progress == Some(self.to_epoch) {
                g.commit_in_progress = None;
            }
        }
    }
}

impl MigrationFenceAuthority {
    /// Create a new fence authority with initial epoch, leader term, lease term, and expiry.
    pub fn new(
        min_placement_epoch: PlacementEpoch,
        current_leader_term: LeaderTerm,
        min_lease_term: LeaseTerm,
        lease_expires_at_ns: u64,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FenceAuthorityInner {
                min_placement_epoch,
                commit_in_progress: None,
                current_leader_term,
                min_lease_term,
                lease_revoked: false,
                lease_expires_at_ns,
            })),
        }
    }

    /// Snapshot the current [`MigrationLeaseFence`] token.
    pub fn current_fence(&self) -> MigrationLeaseFence {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        MigrationLeaseFence {
            lease_term: g.min_lease_term,
            leader_term: g.current_leader_term,
            expires_at_ns: g.lease_expires_at_ns,
            revoked: g.lease_revoked,
        }
    }

    /// Return the current minimum accepted placement epoch.
    pub fn min_placement_epoch(&self) -> PlacementEpoch {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .min_placement_epoch
    }

    /// Expire/revoke the worker lease (used to fence a move on lease loss).
    pub fn expire_lease(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.lease_revoked = true;
        g.lease_expires_at_ns = 0;
    }

    /// Advance the consensus leader term (fencing any in-flight move from an older leader).
    pub fn advance_leader_term(&self) -> LeaderTerm {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.current_leader_term = LeaderTerm(g.current_leader_term.0.saturating_add(1));
        g.current_leader_term
    }

    /// Verify strict monotonic epoch transition (`to_epoch == from_epoch + 1`) and
    /// `from_epoch >= min_placement_epoch`.
    pub fn verify_epoch_transition(
        &self,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
    ) -> Result<(), MigrationError> {
        let expected_to = from_epoch.0.checked_add(1).map(PlacementEpoch).ok_or(
            MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            },
        )?;
        if to_epoch != expected_to {
            return Err(MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            });
        }
        let min_epoch = self.min_placement_epoch();
        if from_epoch < min_epoch {
            return Err(MigrationError::StalePlacementEpoch {
                expected_min: min_epoch,
                actual: from_epoch,
            });
        }
        Ok(())
    }

    /// Verify that `fence` matches the active leader term, lease term, and has not expired.
    pub fn verify_fence(&self, fence: &MigrationLeaseFence) -> Result<(), MigrationError> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if fence.leader_term != g.current_leader_term {
            return Err(MigrationError::LeaderChanged {
                expected: g.current_leader_term,
                actual: fence.leader_term,
            });
        }
        let now_ns = host().monotonic_nanos();
        if g.lease_revoked
            || fence.revoked
            || fence.lease_term < g.min_lease_term
            || now_ns >= g.lease_expires_at_ns
            || now_ns >= fence.expires_at_ns
        {
            return Err(MigrationError::LeaseExpired);
        }
        Ok(())
    }

    /// Advance the minimum placement epoch floor to `committed_epoch` after commit.
    pub fn advance_epoch(&self, committed_epoch: PlacementEpoch) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if committed_epoch > g.min_placement_epoch {
            g.min_placement_epoch = committed_epoch;
        }
    }

    /// Phase 1 of an atomic two-phase placement-epoch commit.
    ///
    /// Under a single lock acquisition, verifies `fence` and the strict monotonic epoch
    /// transition (`to_epoch == from_epoch + 1`, `from_epoch >= min_placement_epoch`),
    /// and rejects any concurrent in-flight commit (`commit_in_progress.is_some()`).
    ///
    /// Records `commit_in_progress = Some(to_epoch)` without advancing `min_placement_epoch`
    /// yet. Call [`CommitEpochGuard::commit`] once `CommitReceived` has been sent to
    /// finalize the epoch advancement, or drop the guard on failure to roll back cleanly.
    pub fn try_begin_commit_epoch(
        &self,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        fence: &MigrationLeaseFence,
    ) -> Result<CommitEpochGuard<'_>, MigrationError> {
        let expected_to = from_epoch.0.checked_add(1).map(PlacementEpoch).ok_or(
            MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            },
        )?;
        if to_epoch != expected_to {
            return Err(MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            });
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if fence.leader_term != g.current_leader_term {
            return Err(MigrationError::LeaderChanged {
                expected: g.current_leader_term,
                actual: fence.leader_term,
            });
        }
        let now_ns = host().monotonic_nanos();
        if g.lease_revoked
            || fence.revoked
            || fence.lease_term < g.min_lease_term
            || now_ns >= g.lease_expires_at_ns
            || now_ns >= fence.expires_at_ns
        {
            return Err(MigrationError::LeaseExpired);
        }
        if from_epoch < g.min_placement_epoch {
            return Err(MigrationError::StalePlacementEpoch {
                expected_min: g.min_placement_epoch,
                actual: from_epoch,
            });
        }
        if let Some(in_flight) = g.commit_in_progress {
            return Err(MigrationError::StalePlacementEpoch {
                expected_min: in_flight,
                actual: from_epoch,
            });
        }
        g.commit_in_progress = Some(to_epoch);
        Ok(CommitEpochGuard {
            authority: self,
            to_epoch,
            committed: false,
        })
    }

    /// Atomically verify `fence` and the strict monotonic epoch transition
    /// (`to_epoch == from_epoch + 1`, `from_epoch >= min_placement_epoch`), and advance
    /// `min_placement_epoch` to `to_epoch`.
    pub fn try_commit_epoch(
        &self,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        fence: &MigrationLeaseFence,
    ) -> Result<(), MigrationError> {
        self.try_begin_commit_epoch(from_epoch, to_epoch, fence)?
            .commit();
        Ok(())
    }
}

/// Explicit lifecycle phases of an M11 L1 live migration.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MigrationPhase {
    Idle,
    IntentSent,
    Prepared,
    Frozen,
    TargetReady,
    /// Target acknowledged `Commit` via `CommitReceived`; Source MUST NOT thaw!
    CommitSent,
    /// Target has installed residue and resumed the sandbox.
    Committed,
    /// Source cleanly exited / released sandbox without thawing.
    SourceExited,
    /// Migration aborted strictly before `CommitReceived`; Source resumed cleanly.
    Aborted,
    /// Migration fenced due to lease expiration or leader change mid-move.
    Fenced,
}
