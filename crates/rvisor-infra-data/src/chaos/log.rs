//! Deterministic disk `ENOSPC` and post-write `fdatasync` error decorator for [`DataLog`].

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::log::{BatchEnqueueError, DataLog, DataLogEntry, UnresolvedSync};

use super::faults::FaultController;

/// Transparent [`DataLog`] decorator injecting deterministic pre-write `ENOSPC` refusals and
/// post-write `fdatasync` errors (ambiguous `DataError::Timeout` after inner append succeeds).
///
/// Works around any `Arc<L>` where `L: DataLog + ?Sized` (both [`crate::LocalWalDataLog`] and
/// [`crate::RaftDataLog`]) with zero overhead when fault injection is inactive.
pub struct FaultInjectingDataLog<L: DataLog + ?Sized> {
    inner: Arc<L>,
    node_id: u64,
    faults: Arc<FaultController>,
    active: AtomicBool,
    armed_enospc: AtomicBool,
    armed_fsync_error: AtomicBool,
}

impl<L: DataLog + ?Sized> fmt::Debug for FaultInjectingDataLog<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FaultInjectingDataLog")
            .field("node_id", &self.node_id)
            .field("active", &self.active.load(Ordering::Relaxed))
            .field("last_index", &self.inner.last_index())
            .finish()
    }
}

impl<L: DataLog + ?Sized> FaultInjectingDataLog<L> {
    /// Wrap `inner` with fault injection governed by `faults` for replica `node_id`.
    pub fn new(inner: Arc<L>, node_id: u64, faults: Arc<FaultController>) -> Self {
        Self {
            inner,
            node_id,
            faults,
            active: AtomicBool::new(true),
            armed_enospc: AtomicBool::new(false),
            armed_fsync_error: AtomicBool::new(false),
        }
    }

    /// Borrow the underlying log.
    pub fn inner(&self) -> &Arc<L> {
        &self.inner
    }

    /// Enable or disable fault injection on this specific log decorator.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// Arm a deterministic one-shot pre-write `ENOSPC` refusal for the next write on this log.
    pub fn arm_next_enospc(&self) {
        self.armed_enospc.store(true, Ordering::Release);
    }

    /// Arm a deterministic one-shot post-write `fdatasync` error for the next write/sync on this
    /// log.
    pub fn arm_next_fsync_error(&self) {
        self.armed_fsync_error.store(true, Ordering::Release);
    }

    fn is_enabled(&self) -> bool {
        self.active.load(Ordering::Acquire) && self.faults.is_active()
    }

    fn check_pre_write_enospc(&self) -> Result<(), DataError> {
        if !self.is_enabled() {
            return Ok(());
        }
        if self.armed_enospc.swap(false, Ordering::AcqRel) {
            self.faults
                .record_disk_enospc_injected(self.node_id, "one-shot pre-write ENOSPC injected");
            return Err(DataError::Io(
                "injected disk ENOSPC (No space left on device)".into(),
            ));
        }
        if self.faults.should_inject_disk_enospc(self.node_id) {
            return Err(DataError::Io(
                "injected disk ENOSPC (No space left on device)".into(),
            ));
        }
        Ok(())
    }

    fn check_post_write_fsync_error(&self) -> Result<(), DataError> {
        if !self.is_enabled() {
            return Ok(());
        }
        if self.armed_fsync_error.swap(false, Ordering::AcqRel) {
            self.faults.record_disk_fsync_error_injected(
                self.node_id,
                "one-shot post-write fdatasync error injected",
            );
            return Err(DataError::Timeout(
                "injected disk fsync error; commit outcome unknown".into(),
            ));
        }
        if self.faults.should_inject_disk_fsync_error(self.node_id) {
            return Err(DataError::Timeout(
                "injected disk fsync error; commit outcome unknown".into(),
            ));
        }
        Ok(())
    }
}

impl<L: DataLog + ?Sized> DataLog for FaultInjectingDataLog<L> {
    fn check_state(&self) -> Result<(), DataError> {
        self.inner.check_state()
    }

    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.check_pre_write_enospc()?;
        let idx = self.inner.append(payload)?;
        self.check_post_write_fsync_error()?;
        Ok(idx)
    }

    fn proposal_timeout(&self) -> Duration {
        self.inner.proposal_timeout()
    }

    fn actor_read_index(&self) -> Result<u64, DataError> {
        self.inner.actor_read_index()
    }

    fn refusal_generation(&self) -> u64 {
        self.inner.refusal_generation()
    }

    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        self.check_pre_write_enospc()?;
        let idx = self.inner.append_for_term(payload, term)?;
        self.check_post_write_fsync_error()?;
        Ok(idx)
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        self.check_pre_write_enospc()?;
        let res = self.inner.append_enqueue(payload)?;
        if res.1 == 0 {
            self.check_post_write_fsync_error()?;
        }
        Ok(res)
    }

    fn append_enqueue_for_term(
        &self,
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.check_pre_write_enospc()?;
        let res =
            self.inner
                .append_enqueue_for_term(payload, expected_term, unless_refused_since)?;
        if res.1 == 0 {
            self.check_post_write_fsync_error()?;
        }
        Ok(res)
    }

    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        self.check_pre_write_enospc()?;
        let res = self.inner.append_enqueue_prefixed(prefix, payload)?;
        if res.1 == 0 {
            self.check_post_write_fsync_error()?;
        }
        Ok(res)
    }

    fn append_enqueue_prefixed_for_term(
        &self,
        prefix: &[u8],
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.check_pre_write_enospc()?;
        let res = self.inner.append_enqueue_prefixed_for_term(
            prefix,
            payload,
            expected_term,
            unless_refused_since,
        )?;
        if res.1 == 0 {
            self.check_post_write_fsync_error()?;
        }
        Ok(res)
    }

    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        if let Err(err) = self.check_pre_write_enospc() {
            return Err(BatchEnqueueError::all(err));
        }
        let res = self.inner.append_batch_enqueue(payloads)?;
        if res.1 == 0
            && let Err(err) = self.check_post_write_fsync_error()
        {
            return Err(BatchEnqueueError {
                written_prefix: payloads.len(),
                error: err,
            });
        }
        Ok(res)
    }

    fn append_batch_enqueue_for_term(
        &self,
        payloads: &[Vec<u8>],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        if let Err(err) = self.check_pre_write_enospc() {
            return Err(BatchEnqueueError::all(err));
        }
        let res = self.inner.append_batch_enqueue_for_term(
            payloads,
            expected_term,
            unless_refused_since,
        )?;
        if res.1 == 0
            && let Err(err) = self.check_post_write_fsync_error()
        {
            return Err(BatchEnqueueError {
                written_prefix: payloads.len(),
                error: err,
            });
        }
        Ok(res)
    }

    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        self.inner.wait_synced(sync_token)?;
        if sync_token != 0 {
            self.check_post_write_fsync_error()?;
        }
        Ok(())
    }

    fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
        let idx = self.inner.wait_synced_index(sync_token)?;
        if sync_token != 0 {
            self.check_post_write_fsync_error()?;
        }
        Ok(idx)
    }

    fn is_unresolved(&self, sync_token: u64) -> bool {
        self.inner.is_unresolved(sync_token)
    }

    fn poll_unresolved(&self, sync_token: u64) -> UnresolvedSync {
        self.inner.poll_unresolved(sync_token)
    }

    fn forget_unresolved(&self, sync_token: u64) {
        self.inner.forget_unresolved(sync_token);
    }

    fn synced_token(&self) -> Option<u64> {
        self.inner.synced_token()
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.check_pre_write_enospc()?;
        let indices = self.inner.append_batch(payloads)?;
        self.check_post_write_fsync_error()?;
        Ok(indices)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.inner.advance_leader_term(term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }

    fn is_replicated(&self) -> bool {
        self.inner.is_replicated()
    }

    fn is_leader(&self) -> bool {
        self.inner.is_leader()
    }

    fn check_leader(&self) -> Result<(), DataError> {
        self.inner.check_leader()
    }

    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.inner.linearize_barrier()
    }

    fn quorum_barrier(&self) -> Result<u64, DataError> {
        self.inner.quorum_barrier()
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        self.inner.state_snapshot()
    }

    fn has_state_snapshot(&self) -> bool {
        self.inner.has_state_snapshot()
    }

    fn compaction_status(&self) -> Option<(u64, u64, u64)> {
        self.inner.compaction_status()
    }

    fn estimated_snapshot_bytes(&self) -> Option<u64> {
        self.inner.estimated_snapshot_bytes()
    }
}
