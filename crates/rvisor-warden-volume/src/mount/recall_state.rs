use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Condvar, Mutex};

use rvisor_protocol::JobId;

use crate::error::VolumeClientError;
use crate::proto::{DirLeaseEpoch, InodeId, LeaseEpoch, RecallNotice};

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) enum LeaseTarget {
    File(InodeId),
    Dir(InodeId),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) enum PendingRelease {
    File {
        inode: InodeId,
        epoch: LeaseEpoch,
    },
    Dir {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
}

impl PendingRelease {
    pub(super) const fn target(self) -> LeaseTarget {
        match self {
            Self::File { inode, .. } => LeaseTarget::File(inode),
            Self::Dir { dir_inode, .. } => LeaseTarget::Dir(dir_inode),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum ReleaseOutcome {
    Released,
    StaleEpoch,
}

#[derive(Default)]
pub(super) struct LeaseRecallState {
    pub(super) in_flight_acquires: HashMap<LeaseTarget, usize>,
    pub(super) active_recalls: HashSet<LeaseTarget>,
    pub(super) waiting_recalls: HashSet<LeaseTarget>,
    pub(super) pending_releases: BTreeSet<PendingRelease>,
    pub(super) deferred_recalls: Vec<RecallNotice>,
    pub(super) recall_failures: HashMap<PendingRelease, u32>,
    pub(super) possible_orphans: HashMap<LeaseTarget, u64>,
    pub(super) next_orphan_seq: u64,
}

pub(super) fn recall_notice_key(notice: &RecallNotice) -> PendingRelease {
    match *notice {
        RecallNotice::FileRecall { inode, epoch, .. } => PendingRelease::File { inode, epoch },
        RecallNotice::DirRecall {
            dir_inode, epoch, ..
        } => PendingRelease::Dir { dir_inode, epoch },
    }
}

pub(super) fn pending_recall_err(target: LeaseTarget, holder_job_id: JobId) -> VolumeClientError {
    match target {
        LeaseTarget::File(inode) => VolumeClientError::LeasePendingRecall {
            inode,
            holder_job_id,
        },
        LeaseTarget::Dir(dir_inode) => VolumeClientError::DirLeasePendingRecall {
            dir_inode,
            holder_job_id,
        },
    }
}

impl LeaseRecallState {
    /// Returns `true` if any in-flight acquire conflicts with `target`.
    ///
    /// File targets match by exact inode; directory targets treat ANY directory acquire as
    /// conflicting with ANY directory recall because an ancestor directory lease covers
    /// nested directories whose mapping may already be cleared or untracked.
    pub(super) fn has_conflicting_in_flight_acquire(&self, target: LeaseTarget) -> bool {
        match target {
            LeaseTarget::File(_) => self.in_flight_acquires.contains_key(&target),
            LeaseTarget::Dir(_) => self
                .in_flight_acquires
                .keys()
                .any(|t| matches!(t, LeaseTarget::Dir(_))),
        }
    }

    /// Returns `true` if any active recall conflicts with `target` (same rule as
    /// [`Self::has_conflicting_in_flight_acquire`]).
    pub(super) fn has_conflicting_active_recall(&self, target: LeaseTarget) -> bool {
        match target {
            LeaseTarget::File(_) => self.active_recalls.contains(&target),
            LeaseTarget::Dir(_) => self
                .active_recalls
                .iter()
                .any(|t| matches!(t, LeaseTarget::Dir(_))),
        }
    }

    /// Returns `true` if any waiting recall conflicts with `target` (same rule as
    /// [`Self::has_conflicting_in_flight_acquire`]).
    pub(super) fn has_conflicting_waiting_recall(&self, target: LeaseTarget) -> bool {
        match target {
            LeaseTarget::File(_) => self.waiting_recalls.contains(&target),
            LeaseTarget::Dir(_) => self
                .waiting_recalls
                .iter()
                .any(|t| matches!(t, LeaseTarget::Dir(_))),
        }
    }

    pub(super) fn push_deferred_recall(&mut self, notice: RecallNotice) {
        let key = recall_notice_key(&notice);
        if !self
            .deferred_recalls
            .iter()
            .any(|existing| recall_notice_key(existing) == key)
        {
            self.deferred_recalls.push(notice);
        }
    }
}

/// RAII guard recording an in-flight lease acquire target until the granted lease is
/// installed locally (or acquisition ends).
pub(super) struct InFlightAcquireGuard<'a> {
    state: &'a Mutex<LeaseRecallState>,
    target: LeaseTarget,
}

impl<'a> InFlightAcquireGuard<'a> {
    pub(super) fn try_enter(
        state: &'a Mutex<LeaseRecallState>,
        target: LeaseTarget,
        job_id: JobId,
    ) -> Result<Self, VolumeClientError> {
        let mut rs = state.lock().unwrap_or_else(|e| e.into_inner());
        if rs.has_conflicting_active_recall(target) || rs.has_conflicting_waiting_recall(target) {
            return Err(pending_recall_err(target, job_id));
        }
        *rs.in_flight_acquires.entry(target).or_insert(0) += 1;
        Ok(Self { state, target })
    }
}

impl Drop for InFlightAcquireGuard<'_> {
    fn drop(&mut self) {
        let mut rs = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = rs.in_flight_acquires.get_mut(&self.target) {
            *count -= 1;
            if *count == 0 {
                rs.in_flight_acquires.remove(&self.target);
            }
        }
    }
}

/// RAII guard recording an active recall on `target` until the recall handler (and any
/// retry-limit give-up release) finishes or unwinds.
pub(super) struct ActiveRecallGuard<'a> {
    state: &'a Mutex<LeaseRecallState>,
    done_cv: &'a Condvar,
    target: LeaseTarget,
}

impl<'a> ActiveRecallGuard<'a> {
    pub(super) fn try_enter(
        state: &'a Mutex<LeaseRecallState>,
        done_cv: &'a Condvar,
        target: LeaseTarget,
        job_id: JobId,
    ) -> Result<Self, VolumeClientError> {
        let mut rs = state.lock().unwrap_or_else(|e| e.into_inner());
        if rs.has_conflicting_in_flight_acquire(target) || rs.has_conflicting_active_recall(target)
        {
            return Err(pending_recall_err(target, job_id));
        }
        rs.active_recalls.insert(target);
        Ok(Self {
            state,
            done_cv,
            target,
        })
    }

    pub(super) fn try_enter_or_defer(
        state: &'a Mutex<LeaseRecallState>,
        done_cv: &'a Condvar,
        target: LeaseTarget,
        notice: RecallNotice,
    ) -> Option<Self> {
        let mut rs = state.lock().unwrap_or_else(|e| e.into_inner());
        let blocked_by_acquire = rs.has_conflicting_in_flight_acquire(target);
        if blocked_by_acquire || rs.has_conflicting_active_recall(target) {
            if blocked_by_acquire {
                rs.waiting_recalls.insert(target);
            }
            rs.push_deferred_recall(notice);
            return None;
        }
        rs.waiting_recalls.remove(&target);
        rs.active_recalls.insert(target);
        Some(Self {
            state,
            done_cv,
            target,
        })
    }
}

impl Drop for ActiveRecallGuard<'_> {
    fn drop(&mut self) {
        let mut rs = self.state.lock().unwrap_or_else(|e| e.into_inner());
        rs.active_recalls.remove(&self.target);
        drop(rs);
        self.done_cv.notify_all();
    }
}
